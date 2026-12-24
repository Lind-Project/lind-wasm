use cage::{
    get_cage, get_shm_length, is_mmap_error, new_shm_segment, shmat_helper, shmdt_helper,
    signal::signal::lind_send_signal, MemoryBackingType, VmmapOps, HEAP_ENTRY_INDEX, SHM_METADATA,
};
use dashmap::mapref::entry::Entry::{Occupied, Vacant};
use fdtables;
use libc::c_void;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use sysdefs::constants::err_const::{get_errno, handle_errno, syscall_error, Errno};
use sysdefs::constants::fs_const::{
    AT_FDCWD, FIOASYNC, FIONBIO, FIONREAD, F_GETLK64, F_SETLK64, F_SETLKW64, MAP_ANONYMOUS,
    MAP_FIXED, MAP_POPULATE, MAP_PRIVATE, MAP_RUNTIME, MAP_SHARED, O_CLOEXEC, PAGESHIFT, PAGESIZE,
    PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE, SHMMAX, SHMMIN, SHM_DEST, SHM_RDONLY,
    STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO, TIOCGWINSZ,
};

use sysdefs::constants::lind_platform_const::{
    FDKIND_KERNEL, MAXFD, RAWPOSIX_CAGEID, 
    RUNTIME_TYPE_LFI, //FIXME: This has nothing to do here, but shared memory requires it for now
    UNUSED_ARG, UNUSED_ID, UNUSED_NAME, WASMTIME_CAGEID,
};
use sysdefs::constants::syscall_const::{MMAP_SYSCALL, MPROTECT_SYSCALL};
use sysdefs::constants::sys_const::{DEFAULT_GID, DEFAULT_UID, SIGPIPE};
use sysdefs::data::fs_struct::{IpcPermStruct, ShmidsStruct};
use sysdefs::{lind_debug_panic, lind_log};
use typemap::cage_helpers::*;
use typemap::datatype_conversion::*;
use typemap::filesystem_helpers::{convert_fstatdata_to_user, convert_statdata_to_user};
use typemap::path_conversion::*;

/// Helper function for close_syscall
///
/// Lind-WASM is running as same Linux-Process from host kernel perspective, so standard IO stream fds
/// shouldn't be closed in Lind-WASM execution, which preventing issues where other threads might
/// reassign these ds, causing unintended behavior or errors.
///
/// This function is registered in `fdtables` when creating the cage
pub fn kernel_close(fdentry: fdtables::FDTableEntry, _count: u64) -> Result<(), i32> {
    let kernel_fd = fdentry.underfd as i32;

    if kernel_fd == STDIN_FILENO || kernel_fd == STDOUT_FILENO || kernel_fd == STDERR_FILENO {
        return Ok(());
    }

    let ret = unsafe { libc::close(kernel_fd) };
    if ret < 0 {
        return Err(handle_errno(get_errno(), "close_syscall"));
    }

    Ok(())
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/openat2.2.html
///
/// Linux `openat` opens the file specified by the path. If path is relative, then
/// it is interpreted relative to the directory referred to by the file descriptor
/// dirfd. If path is absolute, then dirfd is ignored. If dirfd is AT_FDCWD, then
/// current working directory is used.
/// ## Arguments:
///     This call will only have one cageid indicates current cage, and three regular arguments same with Linux
///     - cageid: current cage
///     - dirfd_arg: This argument points to a file descriptor referring to the directory
///     - path_arg: This argument points to a pathname naming the file. User's perspective.
///     - oflag_arg: This argument contains the file status flags and file access modes which will be alloted to
///                 the open file description. The flags are combined together using a bitwise-inclusive-OR and the
///                 result is passed as an argument to the function. We need to check if `O_CLOEXEC` has been set.
///     - mode_arg: This represents the permission of the newly created file. Directly passing to kernel.
///
/// ## Returns:
/// On success, a new file descriptor is returned.  On error, -1 is
/// returned, and errno is set to indicate the error.
pub extern "C" fn openat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    oflag_arg: u64,
    oflag_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let virtual_fd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "open", "path conversion failed")) as i64,
    };
    let oflag = sc_convert_sysarg_to_i32(oflag_arg, oflag_cageid, cageid);
    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);
    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "openat_syscall"
        );
    }
    if virtual_fd == AT_FDCWD {
        // delegate to open_syscall which handles path resolution from CWD
        return open_syscall(
            cageid,
            path_arg,
            path_cageid,
            oflag_arg,
            oflag_cageid,
            mode_arg,
            mode_cageid,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
        );
    } else {
        // Case 2: Specific directory fd
        let host_fd = convert_fd_to_host(virtual_fd as u64, dirfd_cageid, cageid);
        // Return error
        if host_fd < 0 {
            return (handle_errno(-host_fd, "openat")) as i64;
        }

        // Use raw path for dirfd case — sc_convert_path_to_host normalizes to
        // an absolute path which would cause openat to ignore the dirfd.
        let raw_path = match get_cstr(path_arg) {
            Ok(p) => p,
            Err(_) => return (syscall_error(Errno::EINVAL, "openat", "invalid path")) as i64,
        };
        let c_path = match CString::new(raw_path) {
            Ok(c) => c,
            Err(_) => return (syscall_error(Errno::EINVAL, "openat", "invalid path")) as i64,
        };

        let kernel_fd =
            unsafe { libc::openat(host_fd, c_path.as_ptr(), oflag, apply_umask(cageid, mode) as libc::mode_t) };
        if kernel_fd < 0 {
            return (handle_errno(get_errno(), "openat_syscall")) as i64;
        }
        let should_cloexec = (oflag & O_CLOEXEC) != 0;

        match fdtables::get_unused_virtual_fd(
            cageid,
            FDKIND_KERNEL,
            kernel_fd as u64,
            should_cloexec,
            0,
        ) {
            Ok(vfd) => vfd as i64,
            Err(_) => {
                // close the kernel fd if there's an error on getting virtual fd,
                // otherwise the host fd would leak on every EMFILE
                unsafe {
                    libc::close(kernel_fd);
                }
                syscall_error(Errno::EMFILE, "openat_syscall", "Too many files opened") as i64
            }
        }
    }
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/open.2.html
///
/// Linux `open()` syscall will open a file descriptor and set file status and permissions according to user needs. Since we
/// implement a file descriptor management subsystem (called `fdtables`), so we need to open a new virtual fd
/// after getting the kernel fd. `fdtables` currently only manage when a fd should be closed after open, so
/// then we need to set `O_CLOEXEC` flags according to input.
///
/// ## Arguments:
///     This call will only have one cageid indicates current cage, and three regular arguments same with Linux
///     - cageid: current cage
///     - path_arg: This argument points to a pathname naming the file. User's perspective.
///     - oflag_arg: This argument contains the file status flags and file access modes which will be alloted to
///                 the open file description. The flags are combined together using a bitwise-inclusive-OR and the
///                 result is passed as an argument to the function. We need to check if `O_CLOEXEC` has been set.
///     - mode_arg: This represents the permission of the newly created file. Directly passing to kernel.
///
/// ## Returns:
/// same with man page
pub extern "C" fn open_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    oflag_arg: u64,
    oflag_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "open", "path conversion failed")) as i64,
    };
    // Note the cageid here isn't really relevant because the argument is pass-by-value.
    // But it could be checked to ensure it's not set to something unexpected.
    let oflag = sc_convert_sysarg_to_i32(oflag_arg, oflag_cageid, cageid);
    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "open_syscall"
        );
    }

    // Get the kernel fd first
    let kernel_fd = unsafe { libc::open(path.as_ptr(), oflag, apply_umask(cageid, mode)) };

    if kernel_fd < 0 {
        return (handle_errno(get_errno(), "open_syscall")) as i64;
    }

    // Check if `O_CLOEXEC` has been est
    let should_cloexec = (oflag & O_CLOEXEC) != 0;

    // Mapping a new virtual fd and set `O_CLOEXEC` flag
    match fdtables::get_unused_virtual_fd(
        cageid,
        FDKIND_KERNEL,
        kernel_fd as u64,
        should_cloexec,
        0,
    ) {
        Ok(vfd) => vfd as i64,
        Err(_) => {
            // close the kernel fd if there's an error on getting virtual fd,
            // otherwise the host fd would leak on every EMFILE
            unsafe {
                libc::close(kernel_fd);
            }
            syscall_error(Errno::EMFILE, "open_syscall", "Too many files opened") as i64
        }
    }
}

/// Linux creat is open with O_CREAT | O_WRONLY | O_TRUNC.
pub extern "C" fn creat_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !sc_unusedarg(arg3, arg3_cageid) {
        panic!("creat_syscall: unused argument contains unexpected value -- security violation");
    }
    open_syscall(
        cageid,
        path_arg,
        path_cageid,
        (libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC) as u64,
        cageid,
        mode_arg,
        mode_cageid,
        arg4,
        arg4_cageid,
        arg5,
        arg5_cageid,
        arg6,
        arg6_cageid,
    )
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/read.2.html
///
/// Linux `read()` syscall attempts to read up to a specified number of bytes from a file descriptor into a buffer.
/// Since we implement a file descriptor management subsystem (called `fdtables`), we first translate the virtual file
/// descriptor into the corresponding kernel file descriptor before invoking the kernel's `libc::read()` function.
///
/// ## Arguments:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier.
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment.
///     - buf_arg: pointer to a buffer where the read data will be stored (user's perspective).
///     - count_arg: the maximum number of bytes to read from the file descriptor.
///
/// ## Returns:
///     - On success, the number of bytes read is returned (zero indicates end of file).
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn read_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    buf_arg: u64,
    buf_cageid: u64,
    count_arg: u64,
    count_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Convert the virtual fd to the underlying kernel file descriptor.
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "read")) as i64;
    }

    // Convert the user buffer and count.
    let buf = sc_convert_buf(buf_arg, buf_cageid, cageid);
    let count = sc_convert_sysarg_to_usize(count_arg, count_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "read_syscall"
        );
    }

    // Call the underlying libc read.
    let ret = unsafe { libc::read(kernel_fd, buf as *mut c_void, count) as i64 };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "read")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/close.2.html
///
/// Linux `close()` syscall closes a file descriptor. In our implementation, we use a file descriptor management
/// subsystem (called `fdtables`) to handle virtual file descriptors. This syscall removes the virtual file
/// descriptor from the subsystem, and if necessary, closes the underlying kernel file descriptor.
///
/// ## Arguments:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier.
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment to be closed.
///     - arg3, arg4, arg5, arg6: additional arguments which are expected to be unused.
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error (EBADF, EINTR, EIO).
pub extern "C" fn close_syscall(
    cageid: u64,
    vfd_arg: u64,
    _vfd_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "close_syscall"
        );
    }

    match fdtables::close_virtualfd(cageid, vfd_arg) {
        Ok(()) => 0,
        Err(e) => {
            if e == Errno::EBADFD as u64 {
                (syscall_error(Errno::EBADF, "close", "Bad File Descriptor")) as i64
            } else if e == Errno::EINTR as u64 {
                (syscall_error(Errno::EINTR, "close", "Interrupted system call")) as i64
            } else {
                (syscall_error(Errno::EIO, "close", "I/O error")) as i64
            }
        }
    }
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/futex.2.html
///
/// The Linux `futex()` syscall provides a mechanism for fast user-space locking. It allows a process or thread
/// to wait for or wake another process or thread on a shared memory location without invoking heavy kernel-side
/// synchronization primitives unless contention arises. This implementation wraps the futex syscall, allowing
/// direct invocation with the relevant arguments passed from the current cage context.
///
/// Input:
///     - cageid: current cageid
///     - uaddr_arg: pointer to the futex word in user memory
///     - futex_op_arg: operation code indicating futex command type
///     - val_arg: value expected at uaddr or the number of threads to wake
///     - val2_arg: timeout or other auxiliary parameter depending on operation
///     - uaddr2_arg: second address used for requeueing operations
///     - val3_arg: additional value for some futex operations
///
/// ## Returns:
///     - On success: 0 or number of woken threads depending on futex operation
///     - On failure: a negative errno value indicating the syscall error
pub extern "C" fn futex_syscall(
    cageid: u64,
    uaddr_arg: u64,
    _uaddr_cageid: u64,
    futex_op_arg: u64,
    futex_op_cageid: u64,
    val_arg: u64,
    val_cageid: u64,
    timeout_arg: u64,
    _timeout_cageid: u64,
    uaddr2_arg: u64,
    _uaddr2_cageid: u64,
    val3_arg: u64,
    val3_cageid: u64,
) -> i64 {
    let uaddr = uaddr_arg;
    let futex_op = sc_convert_sysarg_to_u32(futex_op_arg, futex_op_cageid, cageid);
    let val = sc_convert_sysarg_to_u32(val_arg, val_cageid, cageid);
    let timeout = timeout_arg;
    let uaddr2 = uaddr2_arg;
    let val3 = sc_convert_sysarg_to_u32(val3_arg, val3_cageid, cageid);

    let ret = unsafe { syscall(SYS_futex, uaddr, futex_op, val, timeout, uaddr2, val3) as i64 };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "futex")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/write.2.html
///
/// Linux `write()` syscall attempts to write `count` bytes from the buffer pointed to by `buf` to the file associated
/// with the open file descriptor, `fd`. RawPOSIX first converts virtual fd to kernel fd due to the `fdtable` subsystem, second
/// translates the `buf_arg` pointer to actual system pointer
///
/// Input:
///     - cageid: current cageid
///     - vfd_arg: virtual file descriptor, needs to be translated kernel fd for future kernel operation
///     - buf_arg: pointer points to a buffer that stores the data
///     - count_arg: length of the buffer
///
/// ## Returns:
///     - Upon successful completion of this call, we return the number of bytes written. This number will never be greater
///         than `count`. The value returned may be less than `count` if the write_syscall() was interrupted by a signal, or
///         if the file is a pipe or FIFO or special file and has fewer than `count` bytes immediately available for writing.
pub extern "C" fn write_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    buf_arg: u64,
    buf_cageid: u64,
    count_arg: u64,
    count_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "write")) as i64;
    }

    let buf = sc_convert_buf(buf_arg, buf_cageid, cageid);
    let count = sc_convert_sysarg_to_usize(count_arg, count_cageid, cageid);
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "write_syscall"
        );
    }

    let ret = unsafe { libc::write(kernel_fd, buf as *const c_void, count) as i64 };

    if ret < 0 {
        let errno = get_errno();
        // Linux delivers SIGPIPE before returning EPIPE on broken pipe writes
        if errno == Errno::EPIPE as i32 {
            lind_send_signal(cageid, SIGPIPE);
        }
        return (handle_errno(errno, "write")) as i64;
    }
    return ret;
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/mkdir.2.html
///
/// Linux `mkdir()` syscall creates a new directory named by the path name pointed to by a path as the input parameter
/// in the function. Since path seen by user is different from actual path on host, we need to convert the path first.
/// RawPOSIX doesn't have any other operations, so all operations will be handled by host. RawPOSIX does error handling
/// for this syscall.
///
/// ## Arguments:
///     - cageid: current cageid
///     - path_arg: This argument points to a pathname naming the file. User's perspective.
///     - mode_arg: This represents the permission of the newly created file. Directly passing to kernel.
///
/// ## Returns:
///     - return zero on success.  On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn mkdir_syscall(
    cageid: u64,
    path_arg: u64,
    path_arg_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_arg_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "mkdir", "path conversion failed")) as i64,
    };
    // Note the cageid here isn't really relevant because the argument is pass-by-value.
    // But it could be checked to ensure it's not set to something unexpected.
    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "mkdir_syscall"
        );
    }

    let ret = unsafe { libc::mkdir(path.as_ptr(), apply_umask(cageid, mode)) };
    // Error handling
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "mkdir")) as i64;
    }
    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/mknod.2.html
///
/// The system call mknod() creates a filesystem node (file, device, special file, or named pipe)
/// named path, with attributes specified by mode and dev. RawPOSIX converts to host path, filters
/// for error in arguments and calls the glibc system call.
///
/// ## Arguments:
///     - cageid: current cageid
///     - path_arg: This argument points to a pathname naming the file. User's perspective.
///     - mode_arg: This represents both the file mode to use and the type of node to be created
///     - dev_arg: If the file type is S_IFCHR or S_IFBLK, dev specifies the major and minor numbers
///                of the newly created device special file; otherwise it is ignored.
///
/// ## Returns:
///     - 0 on success, or a negative errno value (e.g., -EINVAL, -EPERM) on error.
pub extern "C" fn mknod_syscall(
    cageid: u64,
    path_arg: u64,
    path_arg_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    dev_arg: u64,
    dev_arg_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let path = match sc_convert_path_to_host(path_arg, path_arg_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "mknod", "path conversion failed")) as i64,
    };
    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);
    let dev = dev_arg;
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "mknod_syscall"
        );
    }

    let ret = unsafe { libc::mknod(path.as_ptr(), apply_umask(cageid, mode), dev) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "mknod")) as i64;
    }
    (ret) as i64
}

// Keep absolute paths and AT_FDCWD relative to the cage's root/cwd, while
// preserving relative paths for the kernel's directory-fd lookup.
fn resolve_at_path(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    path_arg: u64,
    path_cageid: u64,
) -> Result<(i32, CString), Errno> {
    let path = sc_convert_path_to_host(path_arg, path_cageid, cageid)?;
    let raw_path =
        get_cstr(sc_convert_ptr_to_host(path_arg, path_cageid)).map_err(|_| Errno::EFAULT)?;
    if raw_path.is_empty() {
        return Err(Errno::ENOENT);
    }
    let dirfd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    if raw_path.starts_with('/') || dirfd == AT_FDCWD {
        return Ok((AT_FDCWD, path));
    }
    let host_fd = convert_fd_to_host(dirfd as u64, dirfd_cageid, cageid);
    if host_fd < 0 {
        return Err(
            Errno::from_discriminant(-host_fd)
                .expect("convert_fd_to_host returned an invalid errno"),
        );
    }
    Ok((host_fd, CString::new(raw_path).map_err(|_| Errno::EINVAL)?))
}

/// Create a node relative to a cage directory descriptor (Linux syscall 259).
pub extern "C" fn mknodat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    dev_arg: u64,
    dev_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!("mknodat_syscall: unused arguments contain unexpected values -- security violation");
    }
    let (host_fd, path) = match resolve_at_path(cageid, dirfd_arg, dirfd_cageid, path_arg, path_cageid) {
        Ok(path) => path,
        Err(errno) => {
            return syscall_error(errno, "mknodat", "path or descriptor conversion failed") as i64;
        }
    };
    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);
    // The kernel mknodat ABI takes a 32-bit device number, unlike libc's dev_t.
    let dev = sc_convert_sysarg_to_u32(dev_arg, dev_cageid, cageid);
    let ret = unsafe {
        libc::syscall(
            libc::SYS_mknodat,
            host_fd,
            path.as_ptr(),
            apply_umask(cageid, mode),
            dev,
        )
    };
    if ret < 0 {
        return handle_errno(get_errno(), "mknodat") as i64;
    }
    ret as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/pipe.2.html
///
/// Linux `pipe()` syscall is equivalent to calling `pipe2()` with flags set to zero.
/// Call to the kernel here.
///
/// ## Input:
///     - cageid: current cage identifier.
///     - pipefd_arg: a u64 representing the pointer to the PipeArray (user's perspective).
///     - pipefd_cageid: cage identifier for the pointer argument.
///
/// ## Return:
/// On success, zero is returned.  On error, -1 is returned, errno is
/// set to indicate the error, and pipefd is left unchanged.
pub extern "C" fn pipe_syscall(
    cageid: u64,
    pipefd_arg: u64,
    pipefd_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "pipe_syscall"
        );
    }

    // Convert the u64 pointer into a mutable reference to PipeArray
    let pipefd = match sc_convert_addr_to_pipearray(pipefd_arg, pipefd_cageid, cageid) {
        Ok(p) => p,
        Err(_e) => return (syscall_error(Errno::EFAULT, "pipe", "Invalid address")) as i64,
    };

    // Create an array to hold the two kernel file descriptors
    let mut kernel_fds: [i32; 2] = [0; 2];
    let ret = unsafe { libc::pipe(kernel_fds.as_mut_ptr()) };
    if ret < 0 {
        return (handle_errno(get_errno(), "pipe_syscall")) as i64;
    }

    // Get virtual fd for read end
    let read_vfd = match fdtables::get_unused_virtual_fd(
        cageid,
        FDKIND_KERNEL,
        kernel_fds[0] as u64,
        false,
        0,
    ) {
        Ok(fd) => fd as i32,
        Err(_e) => {
            unsafe {
                libc::close(kernel_fds[0]);
                libc::close(kernel_fds[1]);
            }
            return (syscall_error(
                Errno::EMFILE,
                "pipe_syscall",
                "Failed to get virtual file descriptor",
            )) as i64;
        }
    };

    // Get virtual fd for write end
    let write_vfd = match fdtables::get_unused_virtual_fd(
        cageid,
        FDKIND_KERNEL,
        kernel_fds[1] as u64,
        false,
        0,
    ) {
        Ok(fd) => fd as i32,
        Err(_e) => {
            // close the kernel pipefd if there's an error
            // on getting virtual fd
            unsafe {
                libc::close(kernel_fds[0]);
                libc::close(kernel_fds[1]);
            }
            return (syscall_error(
                Errno::EMFILE,
                "pipe_syscall",
                "Failed to get virtual file descriptor",
            )) as i64;
        }
    };

    // Update PipeArray located in cage linear memory
    pipefd.readfd = read_vfd;
    pipefd.writefd = write_vfd;

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/pipe2.2.html
///
/// Linux `pipe2()` syscall creates a unidirectional data channel and returns two file descriptors,
/// one for reading and one for writing. In our implementation, we first convert the user-supplied
/// pointer to a mutable reference to a PipeArray. Then, we call libc::pipe2() with the provided flags.
/// Finally, we obtain new virtual file descriptors for both ends of the pipe using our fd management
/// subsystem (`fdtables`).
///
/// ## Input:
///     - cageid: current cage identifier.
///     - pipefd_arg: a u64 representing the pointer to the PipeArray (user's perspective).
///     - pipefd_cageid: cage identifier for the pointer argument.
///     - flags_arg: this argument contains flags (e.g., O_CLOEXEC) to be passed to pipe2.
///     - flags_cageid: cage identifier for the flags argument.
///
/// ## Return:
/// On success, zero is returned.  On error, -1 is returned, errno is
/// set to indicate the error, and pipefd is left unchanged.
pub extern "C" fn pipe2_syscall(
    cageid: u64,
    pipefd_arg: u64,
    pipefd_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    // Validate flags (only O_NONBLOCK and O_CLOEXEC are allowed)
    let allowed_flags = fs_const::O_NONBLOCK | fs_const::O_CLOEXEC;
    if flags & !allowed_flags != 0 {
        return (syscall_error(Errno::EINVAL, "pipe2_syscall", "Invalid flags")) as i64;
    }

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "pipe2_syscall"
        );
    }
    // Convert the u64 pointer into a mutable reference to PipeArray
    let pipefd = match sc_convert_addr_to_pipearray(pipefd_arg, pipefd_cageid, cageid) {
        Ok(p) => p,
        Err(_e) => return (syscall_error(Errno::EFAULT, "pipe2", "Invalid address")) as i64,
    };

    // Create an array to hold the two kernel file descriptors
    let mut kernel_fds: [i32; 2] = [0; 2];
    let ret = unsafe { libc::pipe2(kernel_fds.as_mut_ptr(), flags) };
    if ret < 0 {
        return (handle_errno(get_errno(), "pipe2_syscall")) as i64;
    }

    // Check whether O_CLOEXEC is set
    let should_cloexec = (flags & fs_const::O_CLOEXEC) != 0;

    // Get virtual fd for read end
    let read_vfd = match fdtables::get_unused_virtual_fd(
        cageid,
        FDKIND_KERNEL,
        kernel_fds[0] as u64,
        should_cloexec,
        0,
    ) {
        Ok(fd) => fd as i32,
        Err(_e) => {
            // close the kernel pipefd if there's an error
            // on getting virtual fd
            unsafe {
                libc::close(kernel_fds[0]);
                libc::close(kernel_fds[1]);
            }
            return (syscall_error(
                Errno::EMFILE,
                "pipe2_syscall",
                "Failed to get virtual file descriptor",
            )) as i64;
        }
    };

    // Get virtual fd for write end
    let write_vfd = match fdtables::get_unused_virtual_fd(
        cageid,
        FDKIND_KERNEL,
        kernel_fds[1] as u64,
        should_cloexec,
        0,
    ) {
        Ok(fd) => fd as i32,
        Err(_e) => {
            unsafe {
                libc::close(kernel_fds[0]);
                libc::close(kernel_fds[1]);
            }
            return (syscall_error(
                Errno::EMFILE,
                "pipe2_syscall",
                "Failed to get virtual file descriptor",
            )) as i64;
        }
    };

    // Update PipeArray located in cage linear memory
    pipefd.readfd = read_vfd;
    pipefd.writefd = write_vfd;

    (ret) as i64
}

/// Handles the `mmap_syscall`, interacting with the `vmmap` structure.
///
/// This function processes the `mmap_syscall` by updating the `vmmap` entries and performing
/// the necessary mmap operations. The handling logic is as follows:
/// 1. Restrict allowed flags to `MAP_FIXED`, `MAP_SHARED`, `MAP_PRIVATE`, and `MAP_ANONYMOUS`.
/// 2. Disallow `PROT_EXEC`; return `EINVAL` if the `prot` argument includes `PROT_EXEC`.
/// 3. If `MAP_FIXED` is not specified, query the `vmmap` structure to locate an available memory region.
///    Otherwise, use the address provided by the user.
/// 4. Invoke the actual `mmap` syscall with the `MAP_FIXED` flag to configure the memory region's protections.
/// 5. Update the corresponding `vmmap` entry.
///
/// # Arguments
/// * `cageid` - Identifier of the cage that initiated the `mmap` syscall.
/// * `addr` - Starting address of the memory region to mmap.
/// * `len` - Length of the memory region to mmap.
/// * `prot` - Memory protection flags (e.g., `PROT_READ`, `PROT_WRITE`).
/// * `flags` - Mapping flags (e.g., `MAP_SHARED`, `MAP_ANONYMOUS`).
/// * `fildes` - File descriptor associated with the mapping, if applicable.
/// * `off` - Offset within the file, if applicable.
///
/// # Returns
/// * `u32` - Result of the `mmap` operation. See "man mmap" for details
pub extern "C" fn mmap_syscall(
    cageid: u64,
    addr_arg: u64,
    addr_cageid: u64,
    len_arg: u64,
    len_cageid: u64,
    prot_arg: u64,
    prot_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    off_arg: u64,
    off_cageid: u64,
) -> i64 {
    let addr = sc_convert_sysarg_to_usize(addr_arg, addr_cageid, cageid);
    let len = sc_convert_sysarg_to_usize(len_arg, len_cageid, cageid);
    let prot = sc_convert_sysarg_to_i32(prot_arg, prot_cageid, cageid);
    let mut flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);
    let mut fildes = sc_convert_sysarg_to_i32(vfd_arg, vfd_cageid, cageid);
    let off = sc_convert_sysarg_to_i64(off_arg, off_cageid, cageid);

    let cage = get_cage(cageid).unwrap();

    let mut maxprot = PROT_READ | PROT_WRITE;

    // MAP_HUGETLB (and its size encoding in bits 26-31) is not supported.
    // Return EINVAL to match Linux behavior on systems without huge page support.
    if flags & libc::MAP_HUGETLB != 0 {
        return syscall_error(Errno::EINVAL, "mmap", "MAP_HUGETLB not supported") as i64;
    }

    let ignored_flags = MAP_DENYWRITE as i32;

    // Validate flags - only these flags are supported.
    // Unsupported flags trigger a debug panic rather than a silent EINVAL
    // so they surface during development instead of causing mysterious failures.
    let allowed_flags = MAP_FIXED as i32
        | MAP_SHARED as i32
        | MAP_PRIVATE as i32
        | MAP_ANONYMOUS as i32
        | MAP_NORESERVE as i32
        | MAP_POPULATE as i32
        | MAP_STACK as i32
        | MAP_RUNTIME as i32
        | ignored_flags;
    if flags & !allowed_flags != 0 {
        lind_debug_panic!(
            "mmap: unsupported flags {:#x} (allowed: {:#x})",
            flags,
            allowed_flags
        );
    }

    flags &= !ignored_flags;

    //TODO: Runtimes need to choose when to allow PROT_EXEC. 
    // At load time, it needs to be allowed for MPK. 
    // if prot & PROT_EXEC > 0 {
    //     lind_debug_panic("mmap protection flag PROT_EXEC is not allowed in Lind");
    // }

    // check if the provided address is multiple of pages
    if !addr.is_multiple_of(PAGESIZE as usize) {
        return syscall_error(Errno::EINVAL, "mmap", "address it not aligned") as i64;
    }

    // offset should be non-negative and multiple of pages
    if off < 0 {
        return syscall_error(Errno::EINVAL, "mmap", "offset cannot be negative") as i64;
    }
    if !(off as usize).is_multiple_of(PAGESIZE as usize) {
        return syscall_error(Errno::EINVAL, "mmap", "offset it not aligned") as i64;
    }

    // round up length to be multiple of pages
    let Some(rounded_length) = len.checked_next_multiple_of(PAGESIZE as usize) else {
        return syscall_error(Errno::EINVAL, "mmap", "length overflow") as i64;
    };

    let mut vmmap = cage.vmmap.write();
    // The vmmap lock also synchronizes with finish_initialization, so no
    // runtime mapping can be registered after the cage begins guest execution.
    if flags & MAP_RUNTIME as i32 != 0 {
        if !cage.is_initializing.load(Ordering::Acquire) {
            return syscall_error(
                Errno::EINVAL,
                "mmap",
                "MAP_RUNTIME can only be used during cage initialization",
            ) as i64;
        }
        if rounded_length == 0 {
            return syscall_error(Errno::EINVAL, "mmap", "empty runtime mapping") as i64;
        }
    }
    let mut useraddr = addr;
    // if MAP_FIXED is not set, then we need to find an address for the user
    if flags & MAP_FIXED as i32 == 0 {
        let result;

        // pick an address of appropriate size, anywhere
        if useraddr == 0 {
            result = vmmap.find_map_space(rounded_length >> PAGESHIFT, 1);
        } else {
            // use address user provided as hint to find address
            if !vmmap.contains_user_range(useraddr, 1) {
                return syscall_error(Errno::EINVAL, "mmap", "hint outside cage") as i64;
            }
            result = vmmap.find_map_space_with_hint(
                rounded_length >> PAGESHIFT,
                1,
                vmmap.user_to_page_num(useraddr),
            );
        }

        // did not find desired memory region
        if result.is_none() {
            return syscall_error(Errno::ENOMEM, "mmap", "no memory") as i64;
        }

        let space = result.unwrap();
        useraddr = vmmap.page_num_to_user(space.start());
    }

    if !vmmap.contains_user_range(useraddr, rounded_length) {
        return syscall_error(Errno::EINVAL, "mmap", "address range outside cage") as i64;
    }
    if vmmap.overlaps_runtime_reservation(
        vmmap.user_to_page_num(useraddr),
        rounded_length >> PAGESHIFT,
    ) {
        return syscall_error(Errno::EINVAL, "mmap", "runtime-reserved address range") as i64;
    }

    flags |= MAP_FIXED as i32;

    // either MAP_PRIVATE or MAP_SHARED should be set, but not both
    if (flags & MAP_PRIVATE as i32 == 0) == (flags & MAP_SHARED as i32 == 0) {
        return syscall_error(Errno::EINVAL, "mmap", "invalid flags") as i64;
    }

    let sysaddr = vmmap.user_to_sys(useraddr);

    if rounded_length > 0 {
        if flags & MAP_ANONYMOUS as i32 > 0 {
            fildes = -1;
        }

        let result = mmap_inner(
            cageid,
            sysaddr as *mut u8,
            rounded_length as usize,
            prot,
            flags,
            fildes,
            off,
        );

        // Check for error BEFORE sys_to_user conversion
        if is_mmap_error(result) {
            return result as i64;
        }

        if result != sysaddr {
            panic!("MAP_FIXED not fixed");
        }

        let backing = {
            if flags as u32 & MAP_ANONYMOUS > 0 {
                MemoryBackingType::Anonymous
            } else {
                // if we are doing file-backed mapping, we need to set maxprot to the file permission
                let flags = fcntl_syscall(
                    cageid,
                    fildes as u64,
                    vfd_cageid,
                    F_GETFL as u64,
                    flags_cageid,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ) as i32;
                if flags < 0 {
                    return syscall_error(Errno::EINVAL, "mmap", "invalid file descriptor") as i64;
                }
                maxprot &= flags;
                MemoryBackingType::FileDescriptor(fildes as u64)
            }
        };

        let page_num = vmmap.user_to_page_num(useraddr);
        // update vmmap entry
        if let Err(error) = vmmap.add_entry_with_overwrite(
            page_num,
            rounded_length >> PAGESHIFT,
            prot,
            maxprot,
            flags,
            backing,
            off,
            len as i64,
            cageid,
        ) {
            lind_log!(Default, "mmap: failed to record mapping: {error}");
            return syscall_error(Errno::EINVAL, "mmap", "failed to record mapping") as i64;
        }
    }

    useraddr as i64
}

/// Runtime mapping helper for `mmap` and `brk`.
///
/// Translate the virtual fd and request the runtime's host mapping through 3i.
///
/// Returns:
/// - On success: valid page-aligned memory address
/// - On failure: negative errno value cast to usize (non-page-aligned).
pub extern "C" fn mmap_inner(
    cageid: u64,
    addr: *mut u8,
    len: usize,
    prot: i32,
    flags: i32,
    vfd_arg: i32,
    off: i64,
) -> usize {
    let fd = if vfd_arg != -1 {
        match fdtables::translate_virtual_fd(cageid, vfd_arg as u64) {
            Ok(kernel_fd) => kernel_fd.underfd as i32,
            Err(_e) => {
                return syscall_error(Errno::EBADF, "mmap", "Bad File Descriptor") as usize;
            }
        }
    } else {
        -1
    };
    runtime_memory_call(
        cageid,
        MMAP_SYSCALL,
        [
            addr as u64,
            len as u64,
            prot as u64,
            flags as u64,
            fd as u64,
            off as u64,
        ],
    ) as usize
}

/// Supervisor-side memory requests carry host addresses and host fds.
/// The first argument's owner identifies the cage whose runtime must act.
fn runtime_memory_call(cageid: u64, syscall: i32, args: [u64; 6]) -> i64 {
    threei::make_syscall(
        RAWPOSIX_CAGEID,
        syscall as u64,
        UNUSED_NAME,
        WASMTIME_CAGEID,
        args[0],
        cageid,
        args[1],
        UNUSED_ID,
        args[2],
        UNUSED_ID,
        args[3],
        UNUSED_ID,
        args[4],
        UNUSED_ID,
        args[5],
        UNUSED_ID,
    )
}

/// Guest unmaps must not release host address space inside the cage's
/// reservation, so replace pages with anonymous `PROT_NONE` memory.
///
/// Returns 0 on success or a negative errno.
fn release_mapping(cageid: u64, addr: *mut u8, len: usize) -> i64 {
    let ret = mmap_inner(
        cageid,
        addr,
        len,
        PROT_NONE,
        (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as i32,
        -1,
        0,
    );
    if is_mmap_error(ret) {
        return ret as i64;
    }
    assert_eq!(ret, addr as usize, "fixed PROT_NONE mapping moved");
    0
}

/// Handler of the `munmap_syscall`, interacting with the `vmmap` structure.
///
/// This function processes the `munmap_syscall` by updating the `vmmap` entries and managing
/// the unmap operation. The address-space reservation is preserved and the
/// specified region becomes inaccessible.
///
/// # Arguments
/// * `cageid` - Identifier of the cage that calls the `munmap`
/// * `addr` - Starting address of the region to unmap
/// * `length` - Length of the region to unmap
///
/// ## Returns:
///     - 0 on success.
///     - Negative errno on error.
pub extern "C" fn munmap_syscall(
    cageid: u64,
    addr_arg: u64,
    addr_cageid: u64,
    len_arg: u64,
    len_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let addr = sc_convert_to_u8_mut(addr_arg, addr_cageid, cageid);
    let len = sc_convert_sysarg_to_usize(len_arg, len_cageid, cageid);
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "munmap_syscall"
        );
    }

    if len == 0 {
        return (syscall_error(Errno::EINVAL, "munmap", "length cannot be zero")) as i64;
    }

    let cage = get_cage(cageid).unwrap();

    // check if the provided address is multiple of pages
    if !(addr as usize).is_multiple_of(PAGESIZE as usize) {
        return (syscall_error(Errno::EINVAL, "munmap", "address it not aligned")) as i64;
    }

    let Some(rounded_length) = len.checked_next_multiple_of(PAGESIZE as usize) else {
        return syscall_error(Errno::EINVAL, "munmap", "length overflow") as i64;
    };

    let mut vmmap = cage.vmmap.write();

    let Some((req_start, page_count)) = vmmap.calculate_page_range(addr as u64, rounded_length)
    else {
        return syscall_error(Errno::EINVAL, "munmap", "address range outside cage") as i64;
    };
    let req_end = req_start + page_count;

    if vmmap.overlaps_runtime_reservation(req_start, page_count) {
        return syscall_error(Errno::EINVAL, "munmap", "runtime-reserved address range") as i64;
    }
    let overlaps = vmmap.find_unmappable_ranges(req_start, req_end);

    for (act_start, act_end) in overlaps {
        let act_start_addr = vmmap.page_num_to_sys(act_start);
        let act_len = ((act_end - act_start) as usize) << PAGESHIFT;
        let result = release_mapping(cageid, act_start_addr as *mut u8, act_len);
        if result < 0 {
            return result;
        }
    }

    vmmap.remove_entry(req_start, req_end - req_start);

    0
}

/// Handles the `brk_syscall`, interacting with the `vmmap` structure.
///
/// This function processes the `brk_syscall` by updating the `vmmap` entries and performing
/// the necessary operations to adjust the program break. Specifically, it updates the program
/// break by modifying the end of the heap entry (the first entry in `vmmap`) and invokes `mmap`
/// to adjust the memory protection as needed.
///
/// Per man page: the actual Linux system call returns the new program
/// break on success.  On failure, the system call returns the current
/// break.  The glibc wrapper function does some work (i.e., checks
/// whether the new break is less than addr) to provide the 0 and -1
/// return values.
///
/// # Arguments
/// * `cageid` - Identifier of the cage that initiated the `brk` syscall.
/// * `brk` - The new program break address.
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn brk_syscall(
    cageid: u64,
    brk_arg: u64,
    brk_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let brk = sc_convert_sysarg_to_usize(brk_arg, brk_cageid, cageid);
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "brk_syscall"
        );
    }

    let cage = get_cage(cageid).unwrap();

    let mut vmmap = cage.vmmap.write();
    let heap_opt = vmmap.find_page(vmmap.heap_start);

    let heap = if heap_opt.is_none() {
        // if heap page is not found, create an empty heap entry with 0 size
        cage::VmmapEntry::new(
            vmmap.heap_start,
            0,
            (PROT_READ | PROT_WRITE),
            (PROT_READ | PROT_WRITE),
            (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as i32,
            false,
            0,
            0,
            cageid,
            MemoryBackingType::Anonymous,
        )
    } else {
        heap_opt.unwrap().clone()
    };

    assert!(heap.page_num == vmmap.heap_start);

    let old_brk_page = heap.page_num + heap.npages;

    // passing 0 to brk will always return the current brk
    if brk == 0 {
        return vmmap.page_num_to_user(old_brk_page) as i64;
    }
    // round up the break to multiple of pages
    let Some(rounded) = brk.checked_next_multiple_of(PAGESIZE as usize) else {
        return syscall_error(Errno::ENOMEM, "brk", "address overflow") as i64;
    };
    if !vmmap.contains_user_range(rounded, 0) {
        return syscall_error(Errno::ENOMEM, "brk", "address outside cage") as i64;
    }
    let brk_page = vmmap.user_to_page_num(rounded);

    // shrink heap below heap start is not allowed
    if brk_page < vmmap.heap_start {
        return (syscall_error(Errno::ENOMEM, "brk", "no memory")) as i64;
    }
    // if we are incrementing program break, we need to check if we have enough space
    if brk_page > old_brk_page {
        if vmmap.double_ended_iter().any(|(_, entry)| {
            entry.page_num < brk_page
                && entry.page_num.saturating_add(entry.npages) > old_brk_page
        }) {
            return (syscall_error(Errno::ENOMEM, "brk", "no memory")) as i64;
        }
    }

    let old_heap_end_sys = vmmap.page_num_to_sys(old_brk_page) as *mut u8;

    let new_heap_end_usr = vmmap.page_num_to_user(brk_page);
    let new_heap_end_sys = vmmap.user_to_sys(new_heap_end_usr) as *mut u8;

    // if new brk is larger than old brk
    // we need to mmap the new region
    if brk_page > old_brk_page {
        let ret = mmap_inner(
            cageid,
            old_heap_end_sys,
            (brk_page - old_brk_page) * PAGESIZE as usize,
            heap.prot,
            (heap.flags as u32 | MAP_FIXED) as i32,
            -1,
            0,
        );

        // Check for error using page alignment
        if is_mmap_error(ret) {
            return ret as i64;
        }
    }
    // if we are shrinking the brk
    // we need to do something similar to munmap
    // to unmap the extra memory
    else if brk_page < old_brk_page {
        let ret = release_mapping(
            cageid,
            new_heap_end_sys,
            (old_brk_page - brk_page) * PAGESIZE as usize,
        );

        if ret < 0 {
            return ret;
        }
    }
    // only update vmmap state after successful page table adjustments
    if heap.npages != 0 {
        vmmap.remove_entry(heap.page_num, heap.npages).expect("remove old heap entry");
    }
    if brk_page != heap.page_num {
        vmmap.add_entry_with_overwrite(
            heap.page_num,
            brk_page - heap.page_num,
            heap.prot,
            heap.maxprot,
            heap.flags,
            heap.backing,
            heap.file_offset,
            heap.file_size,
            heap.cage_id,
        ).expect("update heap entry");
    }

    // return brk address
    new_heap_end_usr as i64
}

//------------------------------------FCNTL SYSCALL------------------------------------
/// This function will be different in new code base (when splitting out type conversion function)
/// since the conversion from u64 -> i32 in negative number will be different. These lines are repeated
/// in 5 out of 6 fcntl_syscall cases, so wrapped these loc into helper functions to make code cleaner.
///
/// ## Arguments
/// cageid: cage ID associate with virtual file descriptor
/// vfd_arg: virtual file descriptor
///
/// ## Return Type
/// On success:
/// Return corresponding FDTableEntry that contains
/// (1) underlying kernel fd.
/// (2) file descriptor kind.
/// (3) O_CLOEXEC flag.
/// (4) file descriptor specific extra information.
///
/// On error:
/// Return error num EBADF(Bad File Descriptor)
pub fn _fcntl_helper(cageid: u64, vfd_arg: u64) -> Result<fdtables::FDTableEntry, Errno> {
    // `>=`: fds run 0..MAXFD-1, so MAXFD itself is out of range.
    if vfd_arg >= MAXFD as u64 {
        return Err(Errno::EBADF);
    }
    // Get underlying kernel fd
    let wrappedvfd = fdtables::translate_virtual_fd(cageid, vfd_arg);
    if wrappedvfd.is_err() {
        return Err(Errno::EBADF);
    }
    Ok(wrappedvfd.unwrap())
}

/// Reference: https://man7.org/linux/man-pages/man2/fcntl.2.html
///
/// Due to the design of `fdtables` library, different virtual fds created by `dup`/`dup2` are
/// actually refer to the same underlying kernel fd. Therefore, in `fcntl_syscall` we need to
/// handle the cases of `F_DUPFD`, `F_DUPFD_CLOEXEC`, `F_GETFD`, and `F_SETFD` separately.
///
/// Among these, `F_DUPFD` and `F_DUPFD_CLOEXEC` cannot directly use the `dup_syscall` because,
/// in `fcntl`, the duplicated fd is assigned to the lowest available number starting from `arg`,
/// whereas the `dup_syscall` does not have this restriction and instead assigns the lowest
/// available fd number globally.
///
/// Additionally, `F_DUPFD_CLOEXEC` and `F_SETFD` require updating the fd flag information
/// (`O_CLOEXEC`) in fdtables after modifying the underlying kernel fd.
///
/// For all other command operations, after translating the virtual fd to the corresponding
/// kernel fd, they are redirected to the kernel `fcntl` syscall.
///
/// ## Arguments
/// vfd_arg: virtual file descriptor
/// cmd: The operation
/// arg: an optional third argument.  Whether or not this argument is required is determined by op.  
///
/// ## Returns:
///     - For a successful call, the return value depends on the operation:
///       - `F_DUPFD`: The new file descriptor.
///       - `F_GETFD`: Value of file descriptor flags.
///       - `F_GETFL`: Value of file status flags.
///       - `F_GETLEASE`: Type of lease held on file descriptor.
///       - `F_GETOWN`: Value of file descriptor owner.
///       - `F_GETSIG`: Value of signal sent when read or write becomes possible, or zero for traditional SIGIO behavior.
///       - `F_GETPIPE_SZ`, `F_SETPIPE_SZ`: The pipe capacity.
///       - `F_GET_SEALS`: A bit mask identifying the seals that have been set for the inode referred to by fd.
///       - All other commands: Zero.
///     - On error, -1 is returned and errno is set to indicate the error.
///
/// TODO: `F_GETOWN`, `F_SETOWN`, `F_GETOWN_EX`, `F_SETOWN_EX`, `F_GETSIG`, and `F_SETSIG` are used to manage I/O availability signals.
pub extern "C" fn fcntl_syscall(
    cageid: u64,
    vfd_arg: u64,
    _vfd_cageid: u64,
    cmd_arg: u64,
    cmd_cageid: u64,
    int_arg: u64, // arg3: integer value (for F_DUPFD, F_SETFD, F_GETFL, etc.)
    _int_arg_cageid: u64,
    ptr_arg: u64, // arg4: translated host pointer (for F_GETLK, F_SETLK, etc.)
    _ptr_arg_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let cmd = sc_convert_sysarg_to_i32(cmd_arg, cmd_cageid, cageid);

    // Convert int value only, we handle the pointer args if it's a lock operation
    let arg = int_arg as i32;

    // Validate unused arguments
    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fcntl_syscall"
        );
    }

    match (cmd, arg) {
        // Duplicate the file descriptor `vfd_arg` using the lowest-numbered
        // available file descriptor greater than or equal to `arg`. The operation here
        // is quite similar to `dup_syscall`, for specific operation explanation, see
        // comments on `dup_syscall`.
        (F_DUPFD, arg) => {
            // Get fdtable entry
            let vfd = match _fcntl_helper(cageid, vfd_arg) {
                Ok(entry) => entry,
                Err(e) => return (syscall_error(e, "fcntl", "Bad File Descriptor")) as i64,
            };
            // Get lowest-numbered available file descriptor greater than or equal to `arg`
            match fdtables::get_unused_virtual_fd_from_startfd(
                cageid,
                vfd.fdkind,
                vfd.underfd,
                false,
                0,
                arg as u64,
            ) {
                Ok(new_vfd) => return (new_vfd as i32) as i64,
                Err(_) => {
                    return (syscall_error(Errno::EBADF, "fcntl", "Bad File Descriptor")) as i64
                }
            }
        }
        // As for `F_DUPFD`, but additionally set the close-on-exec flag
        // for the duplicate file descriptor.
        (F_DUPFD_CLOEXEC, arg) => {
            // Get fdtable entry
            let vfd = match _fcntl_helper(cageid, vfd_arg) {
                Ok(entry) => entry,
                Err(e) => return (syscall_error(e, "fcntl", "Bad File Descriptor")) as i64,
            };
            // Get lowest-numbered available file descriptor greater than or equal to `arg`
            // and set the `O_CLOEXEC` flag
            match fdtables::get_unused_virtual_fd_from_startfd(
                cageid,
                vfd.fdkind,
                vfd.underfd,
                true,
                0,
                arg as u64,
            ) {
                Ok(new_vfd) => return (new_vfd as i32) as i64,
                Err(_) => {
                    return (syscall_error(Errno::EBADF, "fcntl", "Bad File Descriptor")) as i64
                }
            }
        }
        // Return (as the function result) the file descriptor flags.
        (F_GETFD, ..) => {
            // Get fdtable entry
            let vfd = match _fcntl_helper(cageid, vfd_arg) {
                Ok(entry) => entry,
                Err(e) => return (syscall_error(e, "fcntl", "Bad File Descriptor")) as i64,
            };
            return (vfd.should_cloexec as i64);
        }
        // Set the file descriptor flags to the value specified by arg.
        (F_SETFD, arg) => {
            // Get fdtable entry
            let vfd = match _fcntl_helper(cageid, vfd_arg) {
                Ok(entry) => entry,
                Err(e) => return (syscall_error(e, "fcntl", "Bad File Descriptor")) as i64,
            };
            // Set underlying kernel fd flag
            let ret = unsafe { libc::fcntl(vfd.underfd as i32, cmd, arg) };
            if ret < 0 {
                let errno = get_errno();
                return (handle_errno(errno, "fcntl")) as i64;
            }
            // Set virtual fd flag
            let cloexec_flag: bool = arg != 0;
            match fdtables::set_cloexec(cageid, vfd_arg as u64, cloexec_flag) {
                Ok(_) => return 0,
                Err(_e) => {
                    return (syscall_error(Errno::EBADF, "fcntl", "Bad File Descriptor")) as i64
                }
            }
        }
        // todo: F_GETOWN and F_SETOWN commands are not implemented yet
        (F_GETOWN, ..) => (DEFAULT_GID as i64),
        (F_SETOWN, arg) if arg >= 0 => 0,
        _ => {
            // Get fdtable entry
            let vfd = match _fcntl_helper(cageid, vfd_arg) {
                Ok(entry) => entry,
                Err(e) => return (syscall_error(e, "fcntl", "Bad File Descriptor")) as i64,
            };
            let is_lock_op = cmd == F_GETLK
                || cmd == F_SETLK
                || cmd == F_SETLKW
                || cmd == F_GETLK64
                || cmd == F_SETLK64
                || cmd == F_SETLKW64;

            let ret = if is_lock_op {
                // Lock operation - use ptr_arg (arg4)
                unsafe { libc::fcntl(vfd.underfd as i32, cmd, ptr_arg as *mut c_void) }
            } else {
                // Other operations - use int_arg (arg3)
                unsafe { libc::fcntl(vfd.underfd as i32, cmd, arg) }
            };

            if ret < 0 {
                let errno = get_errno();
                return (handle_errno(errno, "fcntl")) as i64;
            }
            (ret) as i64
        }
    }
}

//------------------------------------LINK SYSCALL------------------------------------
/// Reference: https://man7.org/linux/man-pages/man2/link.2.html
///
/// `link_syscall` creates a new link (hard link) to an existing file.
///
/// ## Arguments:
///  - `cageid`: Identifier of the calling Cage (namespace / process-like container).
///  - `oldpath_arg`: Address of the existing pathname in the caller's address space.
///  - `oldpath_cageid`: Cage ID associated with `oldpath_arg`.
///  - `newpath_arg`: Address of the new pathname in the caller's address space.
///  - `newpath_cageid`: Cage ID associated with `newpath_arg`.
///  - `arg3`–`arg6` and their corresponding `_cageid`: Reserved arguments (must be unused).
///
/// ## Implementation Details:
///  - `link(oldpath, newpath)` is equivalent to `linkat(AT_FDCWD, oldpath, AT_FDCWD,
///    newpath, 0)`, so this call delegates to `linkat_syscall`, which handles path
///    translation, unused-argument validation, and errno normalization.
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn link_syscall(
    cageid: u64,
    oldpath_arg: u64,
    oldpath_cageid: u64,
    newpath_arg: u64,
    newpath_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Validate unused args
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "link_syscall"
        );
    }

    // Delegate to linkat_syscall with both dirfds set to AT_FDCWD and no flags
    linkat_syscall(
        cageid,
        AT_FDCWD as u64,
        cageid,
        oldpath_arg,
        oldpath_cageid,
        AT_FDCWD as u64,
        cageid,
        newpath_arg,
        newpath_cageid,
        0,
        cageid,
        UNUSED_ARG,
        UNUSED_ID,
    )
}

//------------------------------------LINKAT SYSCALL------------------------------------
/// `linkat_syscall` creates a new link (hard link) to an existing file, relative to
/// directory file descriptors.
/// Reference: https://man7.org/linux/man-pages/man2/linkat.2.html
///
/// ## Arguments:
///  - `cageid`: Identifier of the calling Cage (namespace / process-like container).
///  - `olddirfd_arg` / `olddirfd_cageid`: Directory fd that `oldpath` is resolved
///    relative to, or `AT_FDCWD`.
///  - `oldpath_arg` / `oldpath_cageid`: Address of the existing pathname in the caller's
///    address space.
///  - `newdirfd_arg` / `newdirfd_cageid`: Directory fd that `newpath` is resolved
///    relative to, or `AT_FDCWD`.
///  - `newpath_arg` / `newpath_cageid`: Address of the new pathname in the caller's
///    address space.
///  - `flags_arg` / `flags_cageid`: `AT_SYMLINK_FOLLOW` and/or `AT_EMPTY_PATH`.
///  - `arg6` and its corresponding `_cageid`: Reserved argument (must be unused).
///
/// ## Implementation Details:
///  - When a dirfd is `AT_FDCWD`, the corresponding path is translated into a host kernel
///    path with `sc_convert_path_to_host` (normalized relative to the cage's CWD).
///    Otherwise the virtual fd is translated to the underlying kernel fd and the raw
///    (untranslated) path is passed through, letting the kernel resolve it relative to
///    that directory.
///  - The underlying `libc::linkat()` is invoked with the translated fds/paths and flags.
///  - On failure, `errno` is retrieved via `get_errno()` and normalized through `handle_errno()`.
///
/// ## Return Value:
///  - `0` on success.
///  - Negative errno (`EEXIST`, `ENOENT`, `EBADF`, `EFAULT`, etc.) on failure.
pub extern "C" fn linkat_syscall(
    cageid: u64,
    olddirfd_arg: u64,
    olddirfd_cageid: u64,
    oldpath_arg: u64,
    oldpath_cageid: u64,
    newdirfd_arg: u64,
    newdirfd_cageid: u64,
    newpath_arg: u64,
    newpath_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let olddirfd = sc_convert_sysarg_to_i32(olddirfd_arg, olddirfd_cageid, cageid);
    let newdirfd = sc_convert_sysarg_to_i32(newdirfd_arg, newdirfd_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    // Validate unused args
    if !sc_unusedarg(arg6, arg6_cageid) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "linkat_syscall"
        );
    }

    let c_oldpath;
    let old_kernel_fd = if olddirfd == AT_FDCWD {
        c_oldpath = match sc_convert_path_to_host(oldpath_arg, oldpath_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return syscall_error(e, "linkat", "old path conversion failed") as i64,
        };
        AT_FDCWD
    } else {
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, olddirfd as u64);
        if wrappedvfd.is_err() {
            return syscall_error(Errno::EBADF, "linkat", "Bad olddirfd") as i64;
        }
        let vfd = wrappedvfd.unwrap();
        // Use the raw (untranslated) path here intentionally. `sc_convert_path_to_host`
        // resolves relative to CWD, but linkat interprets oldpath relative to olddirfd.
        // The kernel handles that resolution, so we pass the original guest string.
        let tmp_cstr = match get_cstr(oldpath_arg) {
            Ok(p) => p,
            Err(_) => return syscall_error(Errno::EFAULT, "linkat", "invalid oldpath") as i64,
        };
        c_oldpath = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    let c_newpath;
    let new_kernel_fd = if newdirfd == AT_FDCWD {
        c_newpath = match sc_convert_path_to_host(newpath_arg, newpath_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return syscall_error(e, "linkat", "new path conversion failed") as i64,
        };
        AT_FDCWD
    } else {
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, newdirfd as u64);
        if wrappedvfd.is_err() {
            return syscall_error(Errno::EBADF, "linkat", "Bad newdirfd") as i64;
        }
        let vfd = wrappedvfd.unwrap();
        let tmp_cstr = match get_cstr(newpath_arg) {
            Ok(p) => p,
            Err(_) => return syscall_error(Errno::EFAULT, "linkat", "invalid newpath") as i64,
        };
        c_newpath = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    let ret = unsafe {
        libc::linkat(
            old_kernel_fd,
            c_oldpath.as_ptr(),
            new_kernel_fd,
            c_newpath.as_ptr(),
            flags,
        )
    };

    if ret < 0 {
        let errno = get_errno();
        return handle_errno(errno, "linkat") as i64;
    }
    ret as i64
}

//------------------------------------XSTAT SYSCALL------------------------------------
/// `xstat` retrieves file status information (versioned stat interface).
/// Reference: https://man7.org/linux/man-pages/man2/stat.2.html
///
/// ## Arguments:
///  - `vers`: Version parameter for stat structure compatibility.
///  - `pathname`: Path to the file to get status information for.
///  - `statbuf`: Buffer to store the file status information.
///
/// ## Implementation Details:
///  - The path is converted from the RawPOSIX perspective to the host kernel perspective
///    using `sc_convert_path_to_host`, which handles path normalization relative to the cage's CWD.
///  - The underlying libc::stat() is called and results are copied to the user buffer.
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn stat_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    statbuf_arg: u64,
    statbuf_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "stat", "path conversion failed")) as i64,
    };

    // Validate unused args
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "stat_syscall"
        );
    }

    // Declare statbuf by ourselves
    let mut libc_statbuf: stat = unsafe { std::mem::zeroed() };
    let libcret = unsafe { libc::stat(path.as_ptr(), &mut libc_statbuf) };

    if libcret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "xstat")) as i64;
    }

    // Convert libc stat to the cage's expected stat layout and copy to user buffer
    if let Err(e) = convert_statdata_to_user(cageid, statbuf_arg, statbuf_cageid, libc_statbuf) {
        return (syscall_error(e, "xstat", "Bad address")) as i64;
    }

    (libcret) as i64
}

//------------------------------------LSTAT SYSCALL------------------------------------
/// `lstat` retrieves file status information without following symlinks.
/// Reference: https://man7.org/linux/man-pages/man2/lstat.2.html
///
/// ## Arguments:
///  - `pathname`: Path to the file or symlink to get status information for.
///  - `statbuf`: Buffer to store the file status information.
///
/// ## Implementation Details:
///  - Identical to `stat_syscall`, except `libc::lstat` is used instead of `libc::stat`,
///    so symlinks are stat'd directly rather than following to the target.
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn lstat_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    statbuf_arg: u64,
    statbuf_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "lstat", "path conversion failed")) as i64,
    };

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "lstat_syscall"
        );
    }

    let mut libc_statbuf: stat = unsafe { std::mem::zeroed() };
    let libcret = unsafe { libc::lstat(path.as_ptr(), &mut libc_statbuf) }; // <-- only change

    if libcret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "lstat")) as i64;
    }

    if let Err(e) = convert_statdata_to_user(cageid, statbuf_arg, statbuf_cageid, libc_statbuf) {
        return (syscall_error(e, "lstat", "Bad address")) as i64;
    }

    (libcret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/statfs.2.html
///
/// Linux `statfs()` syscall returns information about a mounted filesystem
/// that contains the file or directory specified by `path`.  
/// In RawPOSIX, because each Cage has its own virtualized filesystem view,
/// the path is first translated from the Cage's namespace into the host
/// kernel namespace using `sc_convert_path_to_host`.  
/// After translation, the kernel's `libc::statfs()` is invoked to obtain
/// the filesystem information. The resulting `statfs` structure is then
/// converted into our ABI-stable `FStatData` format and copied into the
/// user-provided buffer in Cage memory.
///
/// ## Input:
/// - `cageid`: Identifier of the current Cage
/// - `path_arg`: Wasm address of the pathname string
/// - `path_cageid`: Cage ID associated with `path_arg`
/// - `statbuf_arg`: Wasm address of the buffer where results will be stored
/// - `statbuf_cageid`: Cage ID associated with `statbuf_arg`
/// - `arg3`–`arg6`: Unused arguments (validated for security)
///
/// ## Return Value:
/// - `0` on success  
/// - `-1` on failure, with `errno` set appropriately
pub extern "C" fn statfs_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    statbuf_arg: u64,
    statbuf_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "statfs", "path conversion failed")) as i64,
    };

    // Validate unused args
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "statfs_syscall"
        );
    }

    // Call host statfs into a local host-side buffer first. Do not let host libc
    // write directly into guest memory, since host libc::statfs layout may differ
    // from the wasm32 statfs layout.
    let mut host_statfs: libc::statfs = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::statfs(path.as_ptr(), &mut host_statfs) };

    if ret < 0 {
        return (handle_errno(get_errno(), "statfs")) as i64;
    }

    if let Err(e) = convert_fstatdata_to_user(cageid, statbuf_arg, statbuf_cageid, host_statfs) {
        return (syscall_error(e, "statfs", "Bad address")) as i64;
    }

    (ret) as i64
}

//------------------------------------FSYNC SYSCALL------------------------------------
/// `fsync` synchronizes a file's in-core state with storage device.
/// Reference: https://man7.org/linux/man-pages/man2/fsync.2.html
///
/// ## Arguments:
///  - `fd`: File descriptor to synchronize.
///
/// ## Implementation Details:
///  - The virtual file descriptor is converted to a kernel file descriptor using `convert_fd_to_host`.
///  - This ensures proper translation between RawPOSIX virtual fds and host kernel fds.
///  - The underlying libc::fsync() is called, which synchronizes both file data and metadata.
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn fsync_syscall(
    cageid: u64,
    fd_arg: u64,
    fd_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let virtual_fd = sc_convert_sysarg_to_i32(fd_arg, fd_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fsync_syscall"
        );
    }

    let kernel_fd = convert_fd_to_host(virtual_fd as u64, fd_cageid, cageid);
    // convert_fd_to_host returns negative errno values on error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "read")) as i64;
    }

    let ret = unsafe { libc::fsync(kernel_fd) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "fsync")) as i64;
    }
    return (ret) as i64;
}

//------------------------------------FDATASYNC SYSCALL------------------------------------
/// `fdatasync` synchronizes a file's data to storage device (but not metadata).
/// Reference: https://man7.org/linux/man-pages/man2/fdatasync.2.html
///
/// ## Arguments:
///  - `fd`: File descriptor to synchronize.
///
/// ## Implementation Details:
///  - The virtual file descriptor is converted to a kernel file descriptor using `convert_fd_to_host`.
///  - This ensures proper translation between RawPOSIX virtual fds and host kernel fds.
///  - The underlying libc::fdatasync() is called, which synchronizes only file data (not metadata
///    like timestamps), making it potentially faster than fsync().
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn fdatasync_syscall(
    cageid: u64,
    fd_arg: u64,
    fd_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let virtual_fd = sc_convert_sysarg_to_i32(fd_arg, fd_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fdatasync_syscall"
        );
    }

    let kernel_fd = convert_fd_to_host(virtual_fd as u64, fd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "read")) as i64;
    }

    let ret = unsafe { libc::fdatasync(kernel_fd) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "fdatasync")) as i64;
    }
    return (ret) as i64;
}

//------------------------------------SYNC_FILE_RANGE SYSCALL------------------------------------
/// `sync_file_range` synchronizes a specific range of bytes in a file to storage device.
/// Reference: https://man7.org/linux/man-pages/man2/sync_file_range.2.html
///
/// ## Arguments:
///  - `fd`: File descriptor to synchronize.
///  - `offset`: Starting byte offset for the range to sync.
///  - `nbytes`: Number of bytes to synchronize.
///  - `flags`: Flags controlling the synchronization behavior.
///
/// ## Implementation Details:
///  - The virtual file descriptor is converted to a kernel file descriptor using `convert_fd_to_host`.
///  - This ensures proper translation between RawPOSIX virtual fds and host kernel fds.
///  - The underlying libc::sync_file_range() is called with the specified byte range and flags.
///  - This is more efficient than fsync() for large files when only a specific range needs syncing.
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn sync_file_range_syscall(
    cageid: u64,
    fd_arg: u64,
    fd_cageid: u64,
    offset_arg: u64,
    offset_cageid: u64,
    nbytes_arg: u64,
    nbytes_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let virtual_fd = sc_convert_sysarg_to_i32(fd_arg, fd_cageid, cageid);
    let offset = sc_convert_sysarg_to_i64(offset_arg, offset_cageid, cageid);
    let nbytes = sc_convert_sysarg_to_i64(nbytes_arg, nbytes_cageid, cageid);
    let flags = sc_convert_sysarg_to_u32(flags_arg, flags_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "sync_file_range_syscall"
        );
    }

    let kernel_fd = convert_fd_to_host(virtual_fd as u64, fd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "sync_file_range")) as i64;
    }

    let ret = unsafe { libc::sync_file_range(kernel_fd, offset, nbytes, flags) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "sync_file_range")) as i64;
    }
    ret as i64
}

//------------------------------------READLINK & READLINKAT SYSCALL------------------------------------
/// Reference: https://man7.org/linux/man-pages/man2/readlink.2.html
///
/// The return value of the readlink syscall indicates the number of bytes written into the buf and -1 if
/// error. The contents of the buf represent the file path that the symbolic link points to. Since the file
/// path perspectives differ between the user application and the host Linux, the readlink implementation
/// requires handling the paths for both the input passed to the Rust kernel libc and the output buffer
/// returned by the kernel libc.
///
/// For the input path, the transformation is straightforward: we normalize it relative to the cage's CWD
/// to convert the user's relative path into an absolute path within the chroot jail.
/// For the output buffer, we need to first verify whether the path written to buf is an absolute
/// path. If it is not, we prepend the current working directory to make it absolute. The result
/// is then truncated to fit within the user-provided buflen, ensuring compliance with the behavior
/// described in the Linux readlink man page, which states that truncation is performed silently if
/// the buffer is too small.
///
/// ## Input:
/// - `cageid`: Identifier of the current Cage
/// - `path_arg`: Address of the symbolic link pathname in Wasm memory
/// - `path_cageid`: Cage ID associated with `path_arg`
/// - `buf_arg`: Address of the user buffer to store the link target
/// - `buf_cageid`: Cage ID associated with `buf_arg`
/// - `buflen_arg`: Size of the user buffer
/// - `buflen_cageid`: Cage ID associated with `buflen_arg`
/// - `arg4`–`arg6`: Unused arguments (validated for security)
///
/// ## Return:
/// - On success: number of bytes placed in `buf` (not null-terminated)  
/// - On failure: `-1`, with `errno` set appropriately
pub extern "C" fn readlink_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    buf_arg: u64,
    _buf_cageid: u64,
    buflen_arg: u64,
    buflen_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "readlink", "path conversion failed")) as i64,
    };
    let buf = buf_arg as *mut u8;
    let buflen = sc_convert_sysarg_to_usize(buflen_arg, buflen_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "readlink_syscall"
        );
    }

    // Call to kernel readlink
    let bytes_written =
        unsafe { libc::readlink(path.as_ptr(), buf as *mut libc::c_char, buflen) as i64 };

    if bytes_written < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "readlink")) as i64;
    }

    (bytes_written as i64)
}

/// `readlinkat` reads the value of a symbolic link relative to a directory file descriptor.
/// Reference: https://man7.org/linux/man-pages/man2/readlinkat.2.html
///
/// ## Arguments:
///  - `dirfd`: Directory file descriptor. If `AT_FDCWD`, it uses the current working directory.
///  - `pathname`: Path to the symbolic link (relative to dirfd).
///  - `buf`: Buffer to store the link target.
///  - `bufsiz`: Size of the buffer.
///
/// There are two cases:
/// Case 1: When `dirfd` is AT_FDCWD:
///   - The path is converted using `sc_convert_path_to_host` and libc::readlink() is called.
///   - This uses the current working directory as the base for relative paths.
///
/// Case 2: When `dirfd` is not AT_FDCWD:
///   - The virtual file descriptor is converted to a kernel file descriptor using `convert_fd_to_host`.
///   - The path is converted using `sc_convert_path_to_host` and libc::readlinkat() is called.
///   - This reads the symlink relative to the specified directory.
///
/// ## Return Value:
///  - Number of bytes placed in `buf` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn readlinkat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    buf_arg: u64,
    buf_cageid: u64,
    buflen_arg: u64,
    buflen_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let virtual_fd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "readlinkat", "path conversion failed")) as i64,
    };
    let buf = sc_convert_to_cchar_mut(buf_arg, buf_cageid, cageid);
    let buflen = sc_convert_sysarg_to_usize(buflen_arg, buflen_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "readlinkat_syscall"
        );
    }

    let ret = if virtual_fd == libc::AT_FDCWD {
        unsafe { libc::readlink(path.as_ptr(), buf, buflen) as i64 }
    } else {
        // Case 2: Specific directory fd
        let kernel_fd = convert_fd_to_host(virtual_fd as u64, dirfd_cageid, cageid);
        // Return error
        if kernel_fd < 0 {
            return (handle_errno(-kernel_fd, "readlinkat")) as i64;
        }

        let raw_path = match get_cstr(path_arg) {
            Ok(p) => p,
            Err(_) => {
                return (syscall_error(
                    Errno::EINVAL,
                    "readlinkat",
                    "invalid  
        path",
                )) as i64
            }
        };

        unsafe {
            libc::readlinkat(kernel_fd, raw_path.as_ptr() as *const c_char, buf, buflen) as i64
        }
    };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "readlinkat")) as i64;
    }

    (ret as i64)
}

//------------------RENAME SYSCALL------------------
/// `rename` changes the name or location of a file.
/// Reference: https://man7.org/linux/man-pages/man2/rename.2.html
///
/// ## Arguments:
///  - `oldpath`: Current path of the file.
///  - `newpath`: New path for the file.
///
/// ## Implementation Details:
///  - Both paths are converted from the RawPOSIX perspective to the host kernel perspective
///    using `sc_convert_path_to_host`, which handles path normalization relative to the cage's CWD.
///  - The underlying libc::rename() is called with both converted paths.
///  - This can move files across directories within the same filesystem.
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn rename_syscall(
    cageid: u64,
    oldpath_arg: u64,
    oldpath_cageid: u64,
    newpath_arg: u64,
    newpath_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let oldpath = match sc_convert_path_to_host(oldpath_arg, oldpath_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "rename", "path conversion failed")) as i64,
    };
    let newpath = match sc_convert_path_to_host(newpath_arg, newpath_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "rename", "path conversion failed")) as i64,
    };

    // Validate unused args
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "rename_syscall"
        );
    }

    let ret = unsafe { libc::rename(oldpath.as_ptr(), newpath.as_ptr()) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "rename")) as i64;
    }
    (ret) as i64
}

//------------------------------------UNLINK & UNLINAT SYSCALL------------------------------------
/// `unlink` removes a file from the filesystem.
/// Reference: https://man7.org/linux/man-pages/man2/unlink.2.html
///
/// ## Arguments:
///  - `pathname`: Path to the file to be removed.
///
/// ## Implementation Details:
///  - The path is converted from the RawPOSIX perspective to the host kernel perspective
///    using `sc_convert_path_to_host`, which handles path normalization relative to the cage's CWD.
///  - The underlying libc::unlink() is called with the converted path.
///
/// ## Return Value:
///  - `0` on success.
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn unlink_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "unlink", "path conversion failed")) as i64,
    };

    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "unlink_syscall"
        );
    }

    let ret = unsafe { libc::unlink(path.as_ptr()) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "unlink")) as i64;
    }

    (ret) as i64
}

/// Reference: https://man7.org/linux/man-pages/man2/unlink.2.html
///
/// `unlinkat` removes a file or directory relative to a directory file descriptor.
///
/// ## Arguments:
/// - `dirfd`: Directory file descriptor. If `AT_FDCWD`, it uses the current working directory.
/// - `pathname`: Path of the file/directory to be removed.
/// - `flags`: Can include `AT_REMOVEDIR` to indicate directory removal.
///
/// There are two cases:
/// Case 1: When `dirfd` is AT_FDCWD:
/// - RawPOSIX maintains its own notion of the current working directory.
/// - We convert the provided relative `pathname` (using `convpath` and `normpath`) into an absolute
///   path relative to the cage's CWD within the chroot jail.
/// - After this conversion, the path is already absolute from the host’s perspective, so `AT_FDCWD`
///   doesn't actually rely on the host’s working directory. This avoids mismatches between RawPOSIX
///   and the host environment.
///
/// Case 2: When `dirfd` is not AT_FDCWD:
/// - We translate the RawPOSIX virtual file descriptor to the corresponding kernel file descriptor.
/// - In this case, we simply create a C string from the provided `pathname` (without further conversion)
///   and let the underlying kernel call resolve the path relative to the directory represented by that fd.
///
/// ## Return Value:
/// - `0` on success.
/// - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn unlinkat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    pathname_arg: u64,
    pathname_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let dirfd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    // Validate unused args - this should never fail in correct implementation
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "unlinkat_syscall"
        );
    }

    let c_path;
    // Determine the appropriate kernel file descriptor and pathname conversion based on dirfd.
    let kernel_fd = if dirfd == AT_FDCWD {
        // Case 1: When AT_FDCWD is used.
        // Convert the provided pathname from the RawPOSIX working directory (which is different from the host's)
        // into an absolute path within the chroot jail.
        c_path = match sc_convert_path_to_host(pathname_arg, pathname_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return (syscall_error(e, "unlinkat", "path conversion failed")) as i64,
        };
        AT_FDCWD
    } else {
        // Case 2: When a specific directory fd is provided.
        // Translate the virtual file descriptor to the corresponding kernel file descriptor.
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, dirfd as u64);
        if wrappedvfd.is_err() {
            return (syscall_error(Errno::EBADF, "unlinkat", "Bad File Descriptor")) as i64;
        }
        let vfd = wrappedvfd.unwrap();
        // For this case, we pass the provided pathname directly.
        let pathname = pathname_arg;
        let tmp_cstr = get_cstr(pathname).unwrap();
        c_path = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    // Call the underlying libc::unlinkat() function with the fd and pathname.
    let ret = unsafe { libc::unlinkat(kernel_fd, c_path.as_ptr(), flags) };

    // If the call failed, retrieve and handle the errno
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "unlinkat")) as i64;
    }
    (ret) as i64
}

//------------------------------------FCHMODAT SYSCALL------------------------------------
/// Reference: https://man7.org/linux/man-pages/man2/fchmodat.2.html
///
/// `fchmodat` changes the permissions of a file relative to a directory fd.
/// Linux syscall 268 has three arguments; Lind's Wasm libc also passes flags.
pub extern "C" fn fchmodat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    pathname_arg: u64,
    pathname_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);
    let Some(runtime) = cage::cage_runtime(cageid) else {
        return syscall_error(Errno::ENODEV, "fchmodat", "Cage runtime not registered") as i64;
    };
    let flags = match runtime.get_cage_abi(cageid) {
        Ok(cage::AbiDescriptor::LinuxX86_64) => 0,
        Ok(cage::AbiDescriptor::Wasm32) => {
            sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid)
        }
        Err(_) => return syscall_error(Errno::EINVAL, "fchmodat", "Unknown cage ABI") as i64,
    };

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fchmodat_syscall"
        );
    }

    let (kernel_fd, c_path) = match resolve_at_path(
        cageid,
        dirfd_arg,
        dirfd_cageid,
        pathname_arg,
        pathname_cageid,
    ) {
        Ok(path) => path,
        Err(errno) => {
            return syscall_error(errno, "fchmodat", "path or descriptor conversion failed") as i64;
        }
    };

    let ret = unsafe { libc::fchmodat(kernel_fd, c_path.as_ptr(), mode, flags) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "fchmodat")) as i64;
    }
    (ret) as i64
}

//------------------------------------FACCESSAT SYSCALL------------------------------------
/// Reference: https://man7.org/linux/man-pages/man2/faccessat.2.html
///
/// `faccessat` checks accessibility of a file relative to a directory fd.
pub extern "C" fn faccessat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    pathname_arg: u64,
    pathname_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let dirfd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    let mode = sc_convert_sysarg_to_i32(mode_arg, mode_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "faccessat_syscall"
        );
    }

    let c_path;
    let kernel_fd = if dirfd == AT_FDCWD {
        c_path = match sc_convert_path_to_host(pathname_arg, pathname_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return (syscall_error(e, "faccessat", "path conversion failed")) as i64,
        };
        AT_FDCWD
    } else {
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, dirfd as u64);
        if wrappedvfd.is_err() {
            return (syscall_error(Errno::EBADF, "faccessat", "Bad File Descriptor")) as i64;
        }
        let vfd = wrappedvfd.unwrap();
        let tmp_cstr = get_cstr(pathname_arg).unwrap();
        c_path = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    let ret = unsafe { libc::faccessat(kernel_fd, c_path.as_ptr(), mode, flags) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "faccessat")) as i64;
    }
    (ret) as i64
}

//------------------------------------FSTATAT SYSCALL (newfstatat)------------------------------------
/// Reference: https://man7.org/linux/man-pages/man2/fstatat.2.html
///
/// `fstatat` retrieves stat info for a path relative to a directory fd.
/// Linux's `newfstatat` (262) is what `fts_open` uses for traversal.
pub extern "C" fn fstatat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    pathname_arg: u64,
    pathname_cageid: u64,
    statbuf_arg: u64,
    statbuf_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let dirfd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fstatat_syscall"
        );
    }

    let c_path;
    let kernel_fd = if dirfd == AT_FDCWD {
        c_path = match sc_convert_path_to_host(pathname_arg, pathname_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return (syscall_error(e, "fstatat", "path conversion failed")) as i64,
        };
        AT_FDCWD
    } else {
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, dirfd as u64);
        if wrappedvfd.is_err() {
            return (syscall_error(Errno::EBADF, "fstatat", "Bad File Descriptor")) as i64;
        }
        let vfd = wrappedvfd.unwrap();
        let tmp_cstr = get_cstr(pathname_arg).unwrap();
        c_path = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    let mut libc_statbuf: stat = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::fstatat(kernel_fd, c_path.as_ptr(), &mut libc_statbuf, flags) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "fstatat")) as i64;
    }

    if let Err(e) = convert_statdata_to_user(cageid, statbuf_arg, statbuf_cageid, libc_statbuf) {
        return (syscall_error(e, "fstatat", "Bad address")) as i64;
    }

    (ret) as i64
}

//------------------------------------RENAMEAT / RENAMEAT2 SYSCALLS------------------------------------
/// Internal helper used by both renameat and renameat2.
fn renameat_inner(
    cageid: u64,
    olddirfd: i32,
    oldpath_arg: u64,
    oldpath_cageid: u64,
    newdirfd: i32,
    newpath_arg: u64,
    newpath_cageid: u64,
    flags: u32,
    use_renameat2: bool,
    label: &'static str,
) -> i64 {
    let c_oldpath;
    let old_kernel_fd = if olddirfd == AT_FDCWD {
        c_oldpath = match sc_convert_path_to_host(oldpath_arg, oldpath_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return syscall_error(e, label, "old path conversion failed") as i64,
        };
        AT_FDCWD
    } else {
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, olddirfd as u64);
        if wrappedvfd.is_err() {
            return syscall_error(Errno::EBADF, label, "Bad olddirfd") as i64;
        }
        let vfd = wrappedvfd.unwrap();
        let tmp_cstr = get_cstr(oldpath_arg).unwrap();
        c_oldpath = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    let c_newpath;
    let new_kernel_fd = if newdirfd == AT_FDCWD {
        c_newpath = match sc_convert_path_to_host(newpath_arg, newpath_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return syscall_error(e, label, "new path conversion failed") as i64,
        };
        AT_FDCWD
    } else {
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, newdirfd as u64);
        if wrappedvfd.is_err() {
            return syscall_error(Errno::EBADF, label, "Bad newdirfd") as i64;
        }
        let vfd = wrappedvfd.unwrap();
        let tmp_cstr = get_cstr(newpath_arg).unwrap();
        c_newpath = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    let ret = unsafe {
        if use_renameat2 {
            libc::syscall(
                libc::SYS_renameat2,
                old_kernel_fd,
                c_oldpath.as_ptr(),
                new_kernel_fd,
                c_newpath.as_ptr(),
                flags,
            ) as libc::c_int
        } else {
            libc::renameat(
                old_kernel_fd,
                c_oldpath.as_ptr(),
                new_kernel_fd,
                c_newpath.as_ptr(),
            )
        }
    };
    if ret < 0 {
        let errno = get_errno();
        return handle_errno(errno, label) as i64;
    }
    ret as i64
}

pub extern "C" fn renameat_syscall(
    cageid: u64,
    olddirfd_arg: u64,
    olddirfd_cageid: u64,
    oldpath_arg: u64,
    oldpath_cageid: u64,
    newdirfd_arg: u64,
    newdirfd_cageid: u64,
    newpath_arg: u64,
    newpath_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let olddirfd = sc_convert_sysarg_to_i32(olddirfd_arg, olddirfd_cageid, cageid);
    let newdirfd = sc_convert_sysarg_to_i32(newdirfd_arg, newdirfd_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "renameat_syscall"
        );
    }

    renameat_inner(
        cageid,
        olddirfd,
        oldpath_arg,
        oldpath_cageid,
        newdirfd,
        newpath_arg,
        newpath_cageid,
        0,
        false,
        "renameat",
    )
}

pub extern "C" fn renameat2_syscall(
    cageid: u64,
    olddirfd_arg: u64,
    olddirfd_cageid: u64,
    oldpath_arg: u64,
    oldpath_cageid: u64,
    newdirfd_arg: u64,
    newdirfd_cageid: u64,
    newpath_arg: u64,
    newpath_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let olddirfd = sc_convert_sysarg_to_i32(olddirfd_arg, olddirfd_cageid, cageid);
    let newdirfd = sc_convert_sysarg_to_i32(newdirfd_arg, newdirfd_cageid, cageid);
    let flags = sc_convert_sysarg_to_u32(flags_arg, flags_cageid, cageid);

    if !sc_unusedarg(arg6, arg6_cageid) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "renameat2_syscall"
        );
    }

    renameat_inner(
        cageid,
        olddirfd,
        oldpath_arg,
        oldpath_cageid,
        newdirfd,
        newpath_arg,
        newpath_cageid,
        flags,
        true,
        "renameat2",
    )
}

//------------------------------------CHOWN / LCHOWN / FCHOWNAT SYSCALLS------------------------------------
/// `fchownat` changes the ownership of a file relative to a directory fd.
/// Linux's `chown(path, uid, gid)` is implemented as `fchownat(AT_FDCWD, path, uid, gid, 0)`,
/// and `lchown` as `fchownat(AT_FDCWD, path, uid, gid, AT_SYMLINK_NOFOLLOW)` — but glibc may
/// route them via dedicated syscalls, so we expose all three.
pub extern "C" fn fchownat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    pathname_arg: u64,
    pathname_cageid: u64,
    owner_arg: u64,
    owner_cageid: u64,
    group_arg: u64,
    group_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let dirfd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    let owner = sc_convert_sysarg_to_u32(owner_arg, owner_cageid, cageid);
    let group = sc_convert_sysarg_to_u32(group_arg, group_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    if !sc_unusedarg(arg6, arg6_cageid) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fchownat_syscall"
        );
    }

    let c_path;
    let kernel_fd = if dirfd == AT_FDCWD {
        c_path = match sc_convert_path_to_host(pathname_arg, pathname_cageid, cageid) {
            Ok(path) => path,
            Err(e) => return (syscall_error(e, "fchownat", "path conversion failed")) as i64,
        };
        AT_FDCWD
    } else {
        let wrappedvfd = fdtables::translate_virtual_fd(cageid, dirfd as u64);
        if wrappedvfd.is_err() {
            return (syscall_error(Errno::EBADF, "fchownat", "Bad File Descriptor")) as i64;
        }
        let vfd = wrappedvfd.unwrap();
        let tmp_cstr = get_cstr(pathname_arg).unwrap();
        c_path = CString::new(tmp_cstr).unwrap();
        vfd.underfd as i32
    };

    let ret = unsafe { libc::fchownat(kernel_fd, c_path.as_ptr(), owner, group, flags) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "fchownat")) as i64;
    }
    (ret) as i64
}

pub extern "C" fn chown_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    owner_arg: u64,
    owner_cageid: u64,
    group_arg: u64,
    group_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "chown", "path conversion failed")) as i64,
    };
    let owner = sc_convert_sysarg_to_u32(owner_arg, owner_cageid, cageid);
    let group = sc_convert_sysarg_to_u32(group_arg, group_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "chown_syscall"
        );
    }

    let ret = unsafe { libc::chown(path.as_ptr(), owner, group) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "chown")) as i64;
    }
    (ret) as i64
}

pub extern "C" fn lchown_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    owner_arg: u64,
    owner_cageid: u64,
    group_arg: u64,
    group_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "lchown", "path conversion failed")) as i64,
    };
    let owner = sc_convert_sysarg_to_u32(owner_arg, owner_cageid, cageid);
    let group = sc_convert_sysarg_to_u32(group_arg, group_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "lchown_syscall"
        );
    }

    let ret = unsafe { libc::lchown(path.as_ptr(), owner, group) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "lchown")) as i64;
    }
    (ret) as i64
}

//------------------------------------ACCESS SYSCALL------------------------------------
/// `access` checks whether the calling process can access the file pathname.
/// Reference: https://man7.org/linux/man-pages/man2/access.2.html
/// ## Arguments:
///  - `pathname`: Path to the file to check accessibility.
///  - `mode`: Accessibility check mode (F_OK, R_OK, W_OK, X_OK or combinations).
/// ## Implementation Details:
///  - The path is converted from the RawPOSIX perspective to the host kernel perspective
///    using `sc_convert_path_to_host`, which handles path normalization relative to the cage's CWD.
///  - The mode parameter is passed directly to the underlying libc::access() call.
/// ## Return Value:
///  - `0` on success (file is accessible in the requested mode).
///  - `-1` on failure, with `errno` set appropriately.
pub extern "C" fn access_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    amode_arg: u64,
    amode_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "access", "path conversion failed")) as i64,
    };
    let amode = sc_convert_sysarg_to_i32(amode_arg, amode_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "access_syscall"
        );
    }

    let ret = unsafe { libc::access(path.as_ptr(), amode) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "access")) as i64;
    }
    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/clock_gettime.2.html
///
/// `clock_gettime_syscall` retrieves the time of the specified clock and
/// stores it in a user-provided `timespec` structure.  
///
/// ## Implementation Details:
/// - The `clockid` argument is converted from the Cage's virtual argument
///   into a host `u32`.
/// - The `tp` pointer (destination for the `timespec` result) is translated
///   from Wasm linear memory into a host address via `sc_convert_addr_to_host`.
/// - Unused arguments `arg3`–`arg6` are validated with `sc_unusedarg`.
/// - The underlying `SYS_clock_gettime` syscall is invoked directly with the
///   converted arguments.
/// - On error, `errno` is retrieved with `get_errno()` and normalized through
///   `handle_errno()`.
///
/// ## Arguments:
/// - `cageid`: Identifier of the calling Cage
/// - `clockid_arg`: The clock to be queried (e.g., `CLOCK_REALTIME`)
/// - `tp_arg`: Address of the user buffer for the result `timespec`
/// - `arg3`–`arg6`: Reserved, must be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on failure, with errno set appropriately.
pub extern "C" fn clock_gettime_syscall(
    cageid: u64,
    clockid_arg: u64,
    clockid_cageid: u64,
    tp_arg: u64,
    _tp_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let clockid = sc_convert_sysarg_to_u32(clockid_arg, clockid_cageid, cageid);
    let tp = tp_arg as *mut u8;
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "clock_gettime_syscall"
        );
    }

    let ret = unsafe { syscall(SYS_clock_gettime, clockid, tp) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "clock_gettime")) as i64;
    }

    ret
}

/// Linux Reference: https://man7.org/linux/man-pages/man2/time.2.html
///
/// Returns the current realtime clock in seconds and, if `tloc_arg` is
/// non-null, also stores it there. Reading the clock does not modify any
/// state, so the host syscall is used directly (it validates `tloc_arg`).
///
/// ## Arguments:
/// - `tloc_arg`: Address of an optional `time_t` output buffer
/// - `arg2`–`arg6`: Reserved, must be unused
///
/// ## Returns:
/// - Seconds since the Epoch on success.
/// - -1 on failure, with errno set appropriately.
pub extern "C" fn time_syscall(
    cageid: u64,
    tloc_arg: u64,
    _tloc_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "time_syscall"
        );
    }

    let ret = unsafe { syscall(libc::SYS_time, tloc_arg as *mut libc::time_t) };
    if ret < 0 {
        return (handle_errno(get_errno(), "time")) as i64;
    }
    ret
}

/// Linux Reference: https://man7.org/linux/man-pages/man2/gettimeofday.2.html
///
/// Reads the realtime clock into `tv_arg` and, if requested, the kernel
/// timezone into `tz_arg`. Like `clock_gettime`, this only reads state, so
/// the host syscall is used directly (it validates both buffers).
///
/// ## Arguments:
/// - `tv_arg`: Address of an optional `timeval` output buffer
/// - `tz_arg`: Address of an optional `timezone` output buffer
/// - `arg3`–`arg6`: Reserved, must be unused
///
/// ## Returns:
/// - 0 on success.
/// - -1 on failure, with errno set appropriately.
pub extern "C" fn gettimeofday_syscall(
    cageid: u64,
    tv_arg: u64,
    _tv_cageid: u64,
    tz_arg: u64,
    _tz_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "gettimeofday_syscall"
        );
    }

    let ret = unsafe {
        syscall(
            libc::SYS_gettimeofday,
            tv_arg as *mut libc::timeval,
            tz_arg as *mut c_void,
        )
    };
    if ret < 0 {
        return (handle_errno(get_errno(), "gettimeofday")) as i64;
    }
    ret
}

/// Applies the cage's virtual umask to the `mode` of a file-creating syscall.
/// The host process umask still applies on top of it.
fn apply_umask(cageid: u64, mode: u32) -> u32 {
    let umask = get_cage(cageid)
        .map(|cage| cage.umask.load(Ordering::Relaxed))
        .unwrap_or(0);
    mode & !umask
}

/// Linux Reference: https://man7.org/linux/man-pages/man2/umask.2.html
///
/// Sets the cage's file mode creation mask and returns the previous one.
/// The mask is kept per cage instead of changing the host umask, which is
/// shared by every cage; `open`, `openat`, `mkdir` and `mknod` apply it.
///
/// ## Arguments:
/// - `mask_arg`: The new mask (only the permission bits `0o777` are used)
/// - `arg2`–`arg6`: Reserved, must be unused
///
/// ## Returns:
/// - The previous mask. This call always succeeds.
pub extern "C" fn umask_syscall(
    cageid: u64,
    mask_arg: u64,
    mask_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let mask = sc_convert_sysarg_to_u32(mask_arg, mask_cageid, cageid) & 0o777;
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "umask_syscall"
        );
    }

    let cage = get_cage(cageid).unwrap();
    cage.umask.swap(mask, Ordering::Relaxed) as i64
}

/// Linux Reference: https://man7.org/linux/man-pages/man2/dup.2.html
///
/// Since the two file descriptors refer to the same open file description, they share file offset
/// and file status flags. Then, in RawPOSIX, we mapped duplicated file descriptor to same underlying
/// kernel fd.
///
/// ## Arguments:
/// - `virtual_fd`: virtual file descriptor
///
/// ## Returns:
///     - On success, the new file descriptor is returned.
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn dup_syscall(
    cageid: u64,
    vfd_arg: u64,
    _vfd_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "dup_syscall"
        );
    }

    let wrappedvfd = fdtables::translate_virtual_fd(cageid, vfd_arg as u64);
    if wrappedvfd.is_err() {
        return syscall_error(Errno::EBADF, "dup", "Bad File Descriptor") as i64;
    }
    let vfd = wrappedvfd.unwrap();
    let ret_kernelfd = unsafe { libc::dup(vfd.underfd as i32) };
    if ret_kernelfd < 0 {
        return handle_errno(get_errno(), "dup") as i64;
    }
    // A full virtual fd table is an EMFILE condition, not a reason to panic inside
    // a syscall. Close the host fd we just created so the failure path does not leak it.
    match fdtables::get_unused_virtual_fd(cageid, vfd.fdkind, ret_kernelfd as u64, false, 0) {
        Ok(ret_vfd) => ret_vfd as i64,
        Err(_) => {
            unsafe {
                libc::close(ret_kernelfd);
            }
            syscall_error(Errno::EMFILE, "dup", "Too many open files") as i64
        }
    }
}

/// dup2() performs the same task as dup(), so we utilize dup() here and mapping underlying kernel
/// fd with specific `new_virutalfd`
///
/// ## Arguments:
/// - `old_virtualfd`: original virtual file descriptor
/// - `new_virtualfd`: specified new virtual file descriptor
///
/// ## Returns:
///     - On success, returns the new file descriptor.
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn dup2_syscall(
    cageid: u64,
    old_vfd_arg: u64,
    _old_vfd_cageid: u64,
    new_vfd_arg: u64,
    _new_vfd_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "dup2_syscall"
        );
    }

    // Validate both virtual fds
    // `>=`: fds run 0..MAXFD-1, so MAXFD itself is out of range. With `>`,
    // dup2(fd, MAXFD) reached get_specific_virtual_fd below, whose EBADF is
    // unwrapped -- a guest could panic the host and take every cage with it.
    if old_vfd_arg >= MAXFD as u64 || new_vfd_arg >= MAXFD as u64 {
        return syscall_error(Errno::EBADF, "dup2", "Bad File Descriptor") as i64;
    } else if old_vfd_arg == new_vfd_arg {
        // Does nothing
        return new_vfd_arg as i64;
    }

    // If the file descriptor newfd was previously open, it is closed before being reused; the
    // close is performed silently (i.e., any errors during the close are not reported by dup2()).
    // This step is handled inside `fdtables`
    match fdtables::translate_virtual_fd(cageid, old_vfd_arg) {
        Ok(old_vfd) => {
            // Request another virtual fd to refer to same underlying kernel fd as `virtual_fd`
            // from input.
            // The two file descriptors do not share file descriptor flags (the
            // close-on-exec flag).  The close-on-exec flag (FD_CLOEXEC; see fcntl_syscall())
            // for the duplicate descriptor is off
            let _ = fdtables::get_specific_virtual_fd(
                cageid,
                new_vfd_arg,
                old_vfd.fdkind,
                old_vfd.underfd,
                false,
                old_vfd.perfdinfo,
            )
            .unwrap();

            return (new_vfd_arg as i64);
        }
        Err(_e) => {
            return (syscall_error(Errno::EBADF, "dup2", "Bad File Descriptor")) as i64;
        }
    }
}

/// dup3() duplicates `old_virtualfd` to `new_virtualfd`, similar to dup2(),
/// but requires the two descriptors to differ and allows setting FD_CLOEXEC via `flags`.
/// It first calls `dup2_syscall` to copy the file descriptor, then sets the close-on-exec flag if requested.

/// ## Arguments:
/// - `old_virtualfd`: source virtual file descriptor
/// - `new_virtualfd`: target virtual file descriptor
/// - `flags`: must be 0 or O_CLOEXEC
///
/// ## Returns:
///     - On success, returns the new file descriptor.
///     - On error, -1 is returned and errno is set to indicate the error (EBADF or EINVAL).
pub extern "C" fn dup3_syscall(
    cageid: u64,
    old_vfd_arg: u64,
    old_vfd_cageid: u64,
    new_vfd_arg: u64,
    new_vfd_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "dup3_syscall"
        );
    }

    // `>=`: see the equivalent bound in dup2_syscall above.
    if old_vfd_arg >= MAXFD as u64 || new_vfd_arg >= MAXFD as u64 {
        return syscall_error(Errno::EBADF, "dup3", "Bad File Descriptor") as i64;
    }

    if old_vfd_arg == new_vfd_arg {
        return syscall_error(Errno::EINVAL, "dup3", "oldfd and newfd must be different") as i64;
    }

    if flags != 0 && flags != O_CLOEXEC {
        return syscall_error(Errno::EINVAL, "dup3", "Invalid flags") as i64;
    }

    let ret = dup2_syscall(
        cageid,
        old_vfd_arg,
        old_vfd_cageid,
        new_vfd_arg,
        new_vfd_cageid,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    );
    if ret < 0 {
        return ret;
    }

    if flags == O_CLOEXEC {
        let _ = fdtables::set_cloexec(cageid, new_vfd_arg, true);
    }

    return (new_vfd_arg as i64);
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/fchdir.2.html
///
/// Linux `fchdir()` syscall changes the current working directory of the calling process to the
/// directory referred to by the open file descriptor `fd`. Since we implement a file descriptor
/// management subsystem (called `fdtables`), we first translate the virtual file descriptor to the
/// corresponding kernel file descriptor before invoking the kernel's `libc::fchdir()` function.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment referring to a directory
///     - arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn fchdir_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "fchdir")) as i64;
    }

    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fchdir_syscall"
        );
    }

    let ret = unsafe { libc::fchdir(kernel_fd) };
    if ret < 0 {
        return (handle_errno(get_errno(), "fchdir")) as i64;
    }

    // Update the cage's current working directory
    // We need to get the current working directory from the kernel to update the cage
    let mut cwd_buf = [0u8; PATH_MAX as usize];
    let cwd_ptr = unsafe { libc::getcwd(cwd_buf.as_mut_ptr() as *mut i8, cwd_buf.len()) };
    if !cwd_ptr.is_null() {
        if let Some(cage) = get_cage(cageid) {
            let host_path = unsafe { std::ffi::CStr::from_ptr(cwd_ptr) }.to_string_lossy();
            let user_path = PathBuf::from(host_path.as_ref());
            let mut cwd = cage.cwd.write();
            *cwd = Arc::new(user_path);
        }
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/writev.2.html
///
/// Linux `writev()` syscall performs scatter-gather output by writing data from multiple buffers
/// to a file descriptor in a single operation. Since we implement a file descriptor management
/// subsystem (called `fdtables`), we first translate the virtual file descriptor to the corresponding
/// kernel file descriptor, then translate the iovec array pointer from cage virtual memory to host
/// memory before invoking the kernel's `libc::writev()` function.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - iov_arg: pointer to an array of iovec structures describing the buffers (user's perspective)
///     - iovcnt_arg: number of iovec structures in the array
///     - arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - On success, the number of bytes written is returned.
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn writev_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    iov_arg: u64,
    iov_cageid: u64,
    iovcnt_arg: u64,
    iovcnt_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "writev")) as i64;
    }

    let iovcnt = sc_convert_sysarg_to_i32(iovcnt_arg, iovcnt_cageid, cageid);
    let iov_ptr = sc_convert_buf(iov_arg, iov_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "writev"
        );
    }

    let ret = unsafe { libc::writev(kernel_fd, iov_ptr as *const libc::iovec, iovcnt) as i64 };
    if ret < 0 {
        return (handle_errno(get_errno(), "writev")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/readv.2.html
///
/// Linux `readv()` syscall performs scatter input by reading data from a file descriptor
/// into multiple buffers in a single operation. Since we implement a file descriptor management
/// subsystem (called `fdtables`), we first translate the virtual file descriptor to the corresponding
/// kernel file descriptor, then translate the iovec array pointer from cage virtual memory to host
/// memory before invoking the kernel's `libc::readv()` function.
///
/// ## Input:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - iov_arg: pointer to an array of iovec structures describing the buffers
///     - iovcnt_arg: number of iovec structures in the array
///     - arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - On success, the number of bytes read is returned.
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn readv_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    iov_arg: u64,
    iov_cageid: u64,
    iovcnt_arg: u64,
    iovcnt_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "readv")) as i64;
    }

    let iovcnt = sc_convert_sysarg_to_i32(iovcnt_arg, iovcnt_cageid, cageid);
    let iov_ptr = sc_convert_buf(iov_arg, iov_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "readv"
        );
    }

    let ret = unsafe { libc::readv(kernel_fd, iov_ptr as *const libc::iovec, iovcnt) as i64 };
    if ret < 0 {
        return (handle_errno(get_errno(), "readv")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/preadv.2.html
///
/// `preadv()` combines the functionality of `readv()` and `pread()`: it performs
/// scatter input from the file at the given offset without changing the file pointer.
///
/// ## Arguments:
///     - vfd_arg: virtual file descriptor
///     - iov_arg: pointer to an array of iovec structures
///     - iovcnt_arg: number of iovec structures
///     - offset_arg: file offset to read from
///
/// ## Returns:
///     - On success, the number of bytes read.
///     - On error, -1 with errno set.
pub extern "C" fn preadv_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    iov_arg: u64,
    iov_cageid: u64,
    iovcnt_arg: u64,
    iovcnt_cageid: u64,
    offset_arg: u64,
    offset_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "preadv")) as i64;
    }

    let iovcnt = sc_convert_sysarg_to_i32(iovcnt_arg, iovcnt_cageid, cageid);
    let iov_ptr = sc_convert_buf(iov_arg, iov_cageid, cageid);
    let offset = sc_convert_sysarg_to_i64(offset_arg, offset_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "preadv_syscall"
        );
    }

    let ret =
        unsafe { libc::preadv(kernel_fd, iov_ptr as *const libc::iovec, iovcnt, offset) as i64 };
    if ret < 0 {
        return (handle_errno(get_errno(), "preadv")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/pwritev.2.html
///
/// `pwritev()` combines the functionality of `writev()` and `pwrite()`: it performs
/// gather output to the file at the given offset without changing the file pointer.
///
/// ## Arguments:
///     - vfd_arg: virtual file descriptor
///     - iov_arg: pointer to an array of iovec structures
///     - iovcnt_arg: number of iovec structures
///     - offset_arg: file offset to write at
///
/// ## Returns:
///     - On success, the number of bytes written.
///     - On error, -1 with errno set.
pub extern "C" fn pwritev_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    iov_arg: u64,
    iov_cageid: u64,
    iovcnt_arg: u64,
    iovcnt_cageid: u64,
    offset_arg: u64,
    offset_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "pwritev")) as i64;
    }

    let iovcnt = sc_convert_sysarg_to_i32(iovcnt_arg, iovcnt_cageid, cageid);
    let iov_ptr = sc_convert_buf(iov_arg, iov_cageid, cageid);
    let offset = sc_convert_sysarg_to_i64(offset_arg, offset_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "pwritev_syscall"
        );
    }

    let ret =
        unsafe { libc::pwritev(kernel_fd, iov_ptr as *const libc::iovec, iovcnt, offset) as i64 };
    if ret < 0 {
        return (handle_errno(get_errno(), "pwritev")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/fstat.2.html
///
/// Linux `fstat()` syscall retrieves information about the file referred to by the open file descriptor `fd`.
/// Since we implement a file descriptor management subsystem (called `fdtables`), we first translate the virtual
/// file descriptor to the corresponding kernel file descriptor, then call the kernel's `libc::fstat()` function.
/// The returned stat structure is converted to our ABI-stable StatData format and copied to the user's buffer.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - stat_arg: pointer to a stat structure where the file information will be stored (user's perspective)
///     - arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn fstat_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    statbuf_arg: u64,
    statbuf_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "fstat")) as i64;
    }

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fstat_syscall"
        );
    }

    // Cast directly to libc::stat and write kernel data into buffer.
    let mut host_stat: libc::stat = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::fstat(kernel_fd, &mut host_stat as *mut libc::stat) };
    if ret < 0 {
        return (handle_errno(get_errno(), "fstat")) as i64;
    }

    // Validate guest buffer range and populate it with the cage's expected stat layout
    if let Err(e) = convert_statdata_to_user(cageid, statbuf_arg, statbuf_cageid, host_stat) {
        return (syscall_error(e, "fstat", "Bad address")) as i64;
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/ftruncate.2.html
///
/// Linux `ftruncate()` syscall truncates the file referred to by the file descriptor `fd` to be at most
/// `length` bytes in size. Since we implement a file descriptor management subsystem (called `fdtables`),
/// we first translate the virtual file descriptor to the corresponding kernel file descriptor, then convert
/// the length argument from u64 to i64 type before invoking the kernel's `libc::ftruncate()` function.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - length_arg: the desired length in bytes for the file truncation
///     - arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn ftruncate_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    length_arg: u64,
    length_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "ftruncate")) as i64;
    }

    let length = sc_convert_sysarg_to_i64(length_arg, length_cageid, cageid);

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "ftruncate_syscall"
        );
    }

    let ret = unsafe { libc::ftruncate(kernel_fd, length) };
    if ret < 0 {
        return (handle_errno(get_errno(), "ftruncate")) as i64;
    }
    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/fstatfs.2.html
///
/// Linux `fstatfs()` syscall returns information about a mounted filesystem referred to by the open file
/// descriptor `fd`. Since we implement a file descriptor management subsystem (called `fdtables`), we first
/// translate the virtual file descriptor to the corresponding kernel file descriptor, then call the kernel's
/// `libc::fstatfs()` function. The returned statfs structure is converted to our ABI-stable FSData format
/// and copied to the user's buffer.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - statfs_arg: pointer to a statfs structure where the filesystem information will be stored (user's perspective)
///     - arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn fstatfs_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    statfs_arg: u64,
    statfs_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "fstatfs")) as i64;
    }

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fstatfs_syscall"
        );
    }

    // 1) Call host fstatfs into a local host variable
    let mut host_statfs: libc::statfs = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::fstatfs(kernel_fd, &mut host_statfs) };
    if ret < 0 {
        return (handle_errno(get_errno(), "fstatfs")) as i64;
    }

    // 2) Validate guest buffer range and populate it with the cage's expected statfs layout
    if let Err(e) = convert_fstatdata_to_user(cageid, statfs_arg, statfs_cageid, host_statfs) {
        return (syscall_error(e, "fstatfs", "Bad address")) as i64;
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getdents64.2.html
///
/// Linux `getdents()` syscall reads several directory entries from the directory referred to by the open file
/// descriptor `fd` into the buffer pointed to by `dirp`. Since we implement a file descriptor management
/// subsystem (called `fdtables`), we first translate the virtual file descriptor to the corresponding kernel
/// file descriptor, then call the kernel's `getdents64` syscall directly to retrieve directory entries.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment referring to a directory
///     - dirp_arg: pointer to a buffer where the directory entries will be stored (user's perspective)
///     - count_arg: size of the buffer pointed to by dirp
///     - arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - On success, the number of bytes read is returned.
///     - On end of directory, 0 is returned.
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn getdents_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    dirp_arg: u64,
    dirp_cageid: u64,
    count_arg: u64,
    count_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "getdents")) as i64;
    }

    let dirp = sc_convert_buf(dirp_arg, dirp_cageid, cageid);
    let count = sc_convert_sysarg_to_usize(count_arg, count_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getdents_syscall"
        );
    }

    let ret =
        unsafe { libc::syscall(libc::SYS_getdents64 as libc::c_long, kernel_fd, dirp, count) };

    (ret as i64)
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/lseek.2.html
///
/// Linux `lseek()` syscall repositions the file offset of the open file description associated with the file
/// descriptor `fd` to the argument `offset` according to the directive `whence`. Since we implement a file
/// descriptor management subsystem (called `fdtables`), we first translate the virtual file descriptor to the
/// corresponding kernel file descriptor, then convert the offset and whence parameters from cage memory before
/// invoking the kernel's `libc::lseek()` function.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - offset_arg: the new offset according to the directive whence
///     - whence_arg: how to interpret the offset (SEEK_SET, SEEK_CUR, or SEEK_END)
///     - arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - On success, the resulting offset location as measured in bytes from the beginning of the file is returned.
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn lseek_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    offset_arg: u64,
    offset_cageid: u64,
    whence_arg: u64,
    whence_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "lseek")) as i64;
    }

    let offset = sc_convert_sysarg_to_i64(offset_arg, offset_cageid, cageid);
    let whence = sc_convert_sysarg_to_i32(whence_arg, whence_cageid, cageid);

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "lseek_syscall"
        );
    }

    let ret = unsafe { libc::lseek(kernel_fd, offset, whence) };
    if ret < 0 {
        return (handle_errno(get_errno(), "lseek")) as i64;
    }

    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/pread.2.html
///
/// Linux `pread()` syscall reads up to `count` bytes from the file descriptor `fd` at the
/// given `offset` without changing the file offset. Since we implement a file descriptor management
/// subsystem (called `fdtables`), we first translate the virtual file descriptor to the corresponding
/// kernel file descriptor, then convert the buffer and offset from cage memory before invoking the
/// kernel's `libc::pread()` function.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - buf_arg: pointer to a buffer where the read data will be stored (user's perspective)
///     - count_arg: the maximum number of bytes to read from the file descriptor
///     - offset_arg: file offset at which the input/output operation takes place
///     - arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - On success, the number of bytes read is returned (zero indicates end of file).
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn pread_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    buf_arg: u64,
    buf_cageid: u64,
    count_arg: u64,
    count_cageid: u64,
    offset_arg: u64,
    offset_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "pread")) as i64;
    }

    let buf = sc_convert_buf(buf_arg, buf_cageid, cageid);
    let count = sc_convert_sysarg_to_usize(count_arg, count_cageid, cageid);
    let offset = sc_convert_sysarg_to_i64(offset_arg, offset_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "pread_syscall"
        );
    }

    let ret = unsafe { libc::pread(kernel_fd, buf as *mut c_void, count, offset) as i64 };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "pread")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/pwrite.2.html
///
/// Linux `pwrite()` syscall writes up to `count` bytes from the buffer pointed to by `buf` to the file
/// associated with the open file descriptor, `fd`, starting at the given `offset` without changing the
/// file offset. Since we implement a file descriptor management subsystem (called `fdtables`), we first
/// translate the virtual file descriptor to the corresponding kernel file descriptor, then convert the
/// buffer, count, and offset from cage memory before invoking the kernel's `libc::pwrite()` function.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - buf_arg: pointer to a buffer that stores the data to be written (user's perspective)
///     - count_arg: the maximum number of bytes to write to the file descriptor
///     - offset_arg: file offset at which the input/output operation takes place
///     - arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - On success, the number of bytes written is returned.
///     - On error, -1 is returned and errno is set to indicate the error.
pub extern "C" fn pwrite_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    buf_arg: u64,
    buf_cageid: u64,
    count_arg: u64,
    count_cageid: u64,
    offset_arg: u64,
    offset_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "pwrite")) as i64;
    }

    let buf = sc_convert_buf(buf_arg, buf_cageid, cageid);
    let count = sc_convert_sysarg_to_usize(count_arg, count_cageid, cageid);
    let offset = sc_convert_sysarg_to_i64(offset_arg, offset_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "pwrite_syscall"
        );
    }

    let ret = unsafe { libc::pwrite(kernel_fd, buf as *const c_void, count, offset) as i64 };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "pwrite")) as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/copy_file_range.2.html
///
/// Linux `copy_file_range()` copies up to `len` bytes from one file descriptor
/// to another. If `off_in` or `off_out` is NULL, the corresponding file offset
/// is used and updated by the kernel. If they are non-NULL, they point to file
/// offsets and the file offsets of the descriptors are not changed.
pub extern "C" fn copy_file_range_syscall(
    cageid: u64,
    fd_in_arg: u64,
    fd_in_cageid: u64,
    off_in_arg: u64,
    off_in_cageid: u64,
    fd_out_arg: u64,
    fd_out_cageid: u64,
    off_out_arg: u64,
    off_out_cageid: u64,
    len_arg: u64,
    len_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
) -> i64 {
    let fd_in = convert_fd_to_host(fd_in_arg, fd_in_cageid, cageid);
    if fd_in < 0 {
        return handle_errno(-fd_in, "copy_file_range") as i64;
    }

    let fd_out = convert_fd_to_host(fd_out_arg, fd_out_cageid, cageid);
    if fd_out < 0 {
        return handle_errno(-fd_out, "copy_file_range") as i64;
    }

    let off_in = if off_in_arg == 0 {
        std::ptr::null_mut()
    } else {
        sc_convert_buf(off_in_arg, off_in_cageid, cageid) as *mut libc::loff_t
    };

    let off_out = if off_out_arg == 0 {
        std::ptr::null_mut()
    } else {
        sc_convert_buf(off_out_arg, off_out_cageid, cageid) as *mut libc::loff_t
    };

    let len = sc_convert_sysarg_to_usize(len_arg, len_cageid, cageid);
    let flags = sc_convert_sysarg_to_u32(flags_arg, flags_cageid, cageid);

    let ret = unsafe {
        libc::syscall(
            libc::SYS_copy_file_range as libc::c_long,
            fd_in,
            off_in,
            fd_out,
            off_out,
            len,
            flags,
        ) as i64
    };

    if ret < 0 {
        return handle_errno(get_errno(), "copy_file_range") as i64;
    }

    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/chdir.2.html
///
/// Linux `chdir()` syscall changes the current working directory of the calling process to the directory
/// specified by path. Since path seen by user is different from actual path on host, we need to convert
/// the path first. RawPOSIX also updates the cage's current working directory in the cage structure after
/// successfully changing the directory, ensuring cage isolation is maintained.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - path_arg: pointer to a pathname naming the directory (user's perspective)
///     - path_cageid: cage identifier for the path argument
///     - arg2, arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn chdir_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "chdir", "path conversion failed")) as i64,
    };

    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "chdir_syscall"
        );
    }

    // Call the kernel chdir function
    let ret = unsafe { libc::chdir(path.as_ptr()) };

    // Error handling
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "chdir")) as i64;
    }

    // Update the cage's current working directory
    if let Some(cage) = get_cage(cageid) {
        let path_string = path.to_string_lossy();
        let user_path = PathBuf::from(path_without_trailing_slashes(path_string.as_ref()));
        let mut cwd = cage.cwd.write();
        *cwd = Arc::new(user_path);
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/rmdir.2.html
///
/// Linux `rmdir()` syscall removes a directory, which must be empty. Since path seen by user is different
/// from actual path on host, we need to convert the path first. RawPOSIX doesn't have any other operations,
/// so all operations will be handled by host. RawPOSIX does error handling for this syscall.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - path_arg: pointer to a pathname naming the directory to be removed (user's perspective)
///     - path_cageid: cage identifier for the path argument
///     - arg2, arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn rmdir_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "rmdir", "path conversion failed")) as i64,
    };

    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "rmdir_syscall"
        );
    }

    // Call the kernel rmdir function
    let ret = unsafe { libc::rmdir(path.as_ptr()) };

    // Error handling
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "rmdir")) as i64;
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/chmod.2.html
///
/// Linux `chmod()` syscall changes the permissions of a file. Since path seen by user is different from
/// actual path on host, we need to convert the path first. The mode argument specifies the permissions
/// to be assigned to the file and is passed directly to the kernel after type conversion.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - path_arg: pointer to a pathname naming the file (user's perspective)
///     - path_cageid: cage identifier for the path argument
///     - mode_arg: the new file permissions (user's perspective)
///     - mode_cageid: cage identifier for the mode argument
///     - arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn chmod_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "chmod", "path conversion failed")) as i64,
    };
    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);

    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "chmod_syscall"
        );
    }

    // Call the kernel chmod function
    let ret = unsafe { libc::chmod(path.as_ptr(), mode) };

    // Error handling
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "chmod")) as i64;
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/fchmod.2.html
///
/// Linux `fchmod()` syscall changes the permissions of an open file referred to by file descriptor `fd`.
/// Since we implement a file descriptor management subsystem (called `fdtables`), we first translate the
/// virtual file descriptor to the corresponding kernel file descriptor, then convert the mode from cage
/// memory before invoking the kernel's `libc::fchmod()` function.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - mode_arg: the new file permissions to be applied to the file
///     - mode_cageid: cage identifier for the mode argument
///     - arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn fchmod_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    mode_arg: u64,
    mode_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "fchmod")) as i64;
    }

    let mode = sc_convert_sysarg_to_u32(mode_arg, mode_cageid, cageid);

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fchmod_syscall"
        );
    }

    let ret = unsafe { libc::fchmod(kernel_fd, mode) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "fchmod")) as i64;
    }
    (ret) as i64
}

//------------------------------------UTIMENSAT SYSCALL------------------------------------
/// Reference to Linux: https://man7.org/linux/man-pages/man2/utimensat.2.html
///
/// `utimensat` updates the access and modification times of a file with
/// nanosecond precision.  Used by `touch`, `cp -p`, and any test that
/// asserts on file timestamps.  `futimens(fd, ts)` is implemented in
/// glibc by calling `utimensat(fd, NULL, ts, 0)`, so a single handler
/// here covers both.
///
/// ## Arguments:
/// - `dirfd`: directory fd; `AT_FDCWD` means "relative to the cage cwd";
///   when `pathname` is NULL, `dirfd` itself is the target file (futimens).
/// - `pathname`: path relative to `dirfd`, or NULL for the futimens form.
/// - `times`: pointer to two `timespec` values [atime, mtime], or NULL
///   meaning "set both to now".  `tv_nsec` may be the special values
///   `UTIME_NOW` or `UTIME_OMIT`.
/// - `flags`: 0 or `AT_SYMLINK_NOFOLLOW`.
///
/// ## Returns:
/// - 0 on success.
/// - negated errno on failure.
pub extern "C" fn utimensat_syscall(
    cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    times_arg: u64,
    _times_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let virtual_fd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "utimensat_syscall"
        );
    }

    // Glibc's __utimensat64_helper has already copied the cage's
    // __timespec64 into a kernel-ABI layout { i64 tv_sec; i64 tv_nsec; }
    // and passed that translated pointer through, so casting directly
    // matches the host kernel's struct timespec.  May be NULL ("now").
    let times = times_arg as *const libc::timespec;

    // Two cases for the path/dirfd combination:
    //   (a) pathname == NULL:  futimens form — operate on the file
    //       referred to by dirfd.  dirfd must be a real fd, not AT_FDCWD.
    //   (b) pathname != NULL:  utimensat form — resolve via cage's path
    //       conversion (handles cwd + chroot), then optionally relative
    //       to dirfd if not AT_FDCWD.
    let ret = if path_arg == 0 {
        if virtual_fd == AT_FDCWD {
            return (syscall_error(Errno::EBADF, "utimensat", "AT_FDCWD with NULL path")) as i64;
        }
        let kernel_fd = convert_fd_to_host(virtual_fd as u64, dirfd_cageid, cageid);
        if kernel_fd < 0 {
            return (handle_errno(-kernel_fd, "utimensat")) as i64;
        }
        // futimens(): glibc routes futimens(fd, ts) as utimensat(fd, NULL, ts, 0).
        // The kernel utimensat syscall accepts NULL path with a real fd, so we
        // forward to libc::futimens (its userspace wrapper around the same).
        unsafe { libc::futimens(kernel_fd, times) }
    } else {
        let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
            Ok(p) => p,
            Err(e) => return (syscall_error(e, "utimensat", "path conversion failed")) as i64,
        };
        if virtual_fd == AT_FDCWD {
            unsafe { libc::utimensat(AT_FDCWD, path.as_ptr(), times, flags) }
        } else {
            let kernel_fd = convert_fd_to_host(virtual_fd as u64, dirfd_cageid, cageid);
            if kernel_fd < 0 {
                return (handle_errno(-kernel_fd, "utimensat")) as i64;
            }
            unsafe { libc::utimensat(kernel_fd, path.as_ptr(), times, flags) }
        }
    };

    if ret < 0 {
        return (handle_errno(get_errno(), "utimensat")) as i64;
    }
    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getcwd.2.html
///
/// `getcwd_syscall` retrieves the current working directory for the calling Cage.
///
/// Unlike directly calling `libc::getcwd`, this implementation uses the Cage's
/// own `cwd` field maintained inside the Cage struct. Each Cage has its own
/// logical working directory, which may differ from the host kernel's notion
/// of the filesystem root. Because of this mismatch between the Cage's root
/// and the kernel root, we cannot delegate to `libc::getcwd` and must instead
/// return the Cage-specific `cwd` value.
///
/// ## Input:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - buf_arg: pointer to a buffer where the current working directory path will be stored (user's perspective)
///     - size_arg: the size of the buffer in bytes
///     - arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - On success, returns 0 after copying the current working directory path to the buffer.
///     - On error, returns -1 and errno is set to indicate the error.
pub extern "C" fn getcwd_syscall(
    cageid: u64,
    buf_arg: u64,
    _buf_cageid: u64,
    size_arg: u64,
    size_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let buf = buf_arg as *mut u8;

    let size = sc_convert_sysarg_to_usize(size_arg, size_cageid, cageid);
    if size == 0 {
        return (syscall_error(Errno::EINVAL, "getcwd", "Size cannot be zero")) as i64;
    }

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getcwd_syscall"
        );
    }

    let cage = get_cage(cageid).unwrap();
    let cwd_container = cage.cwd.read();
    let path = cwd_container.to_str().unwrap();
    // The required size includes the null terminator
    let required_size = path.len() + 1;
    if required_size > size as usize {
        return (syscall_error(Errno::ERANGE, "getcwd_syscall", "Invalid buffer size")) as i64;
    }
    unsafe {
        ptr::copy(path.as_ptr(), buf, path.len());
        *buf.add(path.len()) = 0;
    }

    // std::copy guarantees it copies exactly path.len() bytes.
    let bytes_written: i32 = path.len().try_into().unwrap();

    (bytes_written) as i64
}

/// Truncate a file to a specified length
///
/// ## Arguments:
///     - cageid: current cage identifier
///     - path_arg: pointer to the pathname of the file to truncate
///     - path_cageid: cage identifier for the path argument
///     - length_arg: the new length to truncate the file to
///     - length_cageid: cage identifier for the length argument
///     - arg3, arg4, arg5, arg6: additional arguments which are expected to be unused
///
/// ## Returns:
///     - 0 on success.
///     - -1 on error, with errno set to indicate the error.
pub extern "C" fn truncate_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    length_arg: u64,
    length_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Validate unused arguments
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "truncate_syscall"
        );
    }

    // Type conversion
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "truncate", "path conversion failed")) as i64,
    };
    let length = sc_convert_sysarg_to_i64(length_arg, length_cageid, cageid);

    // Call libc truncate
    let ret = unsafe { libc::truncate(path.as_ptr() as *const i8, length) };

    if ret == -1 {
        let errno = get_errno();
        return (handle_errno(errno, "truncate")) as i64;
    }

    0
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/clock_nanosleep.2.html
///
/// `nanosleep_time64_syscall` suspends execution of the calling Cage for
/// the time interval specified in the requested `timespec` structure.
///
/// ## Implementation Details:
/// - The `req` (requested time) and `rem` (remaining time) pointers are
///   converted from Wasm linear memory to host addresses using
///   `sc_convert_buf`.
/// - Unused arguments `arg5` and `arg6` are validated with `sc_unusedarg`.
/// - The underlying `SYS_clock_nanosleep` syscall is invoked directly.  
/// - On error, `errno` is retrieved and normalized through `handle_errno()`.
///
/// ## Arguments:
/// - `cageid`: Identifier of the calling Cage
/// - `clockid_arg`: The clock against which the sleep interval is measured
/// - `flags_arg`: Flags controlling sleep behavior
/// - `req_arg`: Address of the requested sleep interval (`timespec`)
/// - `rem_arg`: Address of the remaining interval (`timespec`) if interrupted
///
/// ## Returns:
///     - 0 on success.
///     - -1 on failure, with errno set appropriately.
pub extern "C" fn nanosleep_time64_syscall(
    cageid: u64,
    clockid_arg: u64,
    clockid_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    req_arg: u64,
    req_cageid: u64,
    rem_arg: u64,
    rem_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let clockid = sc_convert_sysarg_to_u32(clockid_arg, clockid_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);
    let req = sc_convert_buf(req_arg, req_cageid, cageid);
    let rem = sc_convert_buf(rem_arg, rem_cageid, cageid);
    // would sometimes check, sometimes be a no-op depending on the compiler settings
    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "nanosleep_time64_syscall"
        );
    }
    let ret = unsafe { syscall(SYS_clock_nanosleep, clockid, flags, req, rem) };
    if ret < 0 {
        let errno = get_errno();
        return handle_errno(errno, "nanosleep") as i64;
    }
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/mprotect.2.html
///
/// Linux `mprotect()` syscall changes the protection of memory pages. It sets the protection
/// bits for memory pages in the range [addr, addr+len-1] to prot.
///
/// ## Arguments:
///     - cageid: current cage identifier
///     - addr_arg: pointer to the start of the memory region to change protection for
///     - addr_cageid: cage ID for addr argument validation
///     - len_arg: length of the memory region in bytes
///     - len_cageid: cage ID for len argument validation  
///     - prot_arg: new protection flags (PROT_READ, PROT_WRITE, PROT_EXEC, PROT_NONE)
///     - prot_cageid: cage ID for prot argument validation
///     - arg4, arg4_cageid: unused argument and its cage ID
///     - arg5, arg5_cageid: unused argument and its cage ID
///     - arg6, arg6_cageid: unused argument and its cage ID
///
/// ## Returns:
///     - 0 on success
///     - -1 on error with appropriate errno set
pub extern "C" fn mprotect_syscall(
    cageid: u64,
    addr_arg: u64,
    addr_cageid: u64,
    len_arg: u64,
    len_cageid: u64,
    prot_arg: u64,
    prot_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let addr = sc_convert_to_u8_mut(addr_arg, addr_cageid, cageid);
    let len = sc_convert_sysarg_to_usize(len_arg, len_cageid, cageid);
    let prot = sc_convert_sysarg_to_i32(prot_arg, prot_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "mprotect_syscall"
        );
    }

    // Validate protection flags
    let valid_prot = PROT_READ | PROT_WRITE | PROT_EXEC | PROT_NONE;
    if prot & !valid_prot != 0 {
        return (syscall_error(Errno::EINVAL, "mprotect", "Invalid protection flags")) as i64;
    }

    let cage = get_cage(cageid).unwrap();
    // Round length up to page boundary (mprotect operates on whole pages)
    let Some(rounded_length) = len.checked_next_multiple_of(PAGESIZE as usize) else {
        return syscall_error(Errno::EINVAL, "mprotect", "length overflow") as i64;
    };

    let mut vmmap = cage.vmmap.write();
    if prot & PROT_EXEC != 0 && !cage.is_initializing.load(Ordering::Acquire) {
        return syscall_error(
            Errno::EINVAL,
            "mprotect",
            "PROT_EXEC is not allowed after initialization",
        ) as i64;
    }
    let addr = addr as usize;
    if addr % PAGESIZE as usize != 0 {
        return syscall_error(Errno::EINVAL, "mprotect", "address is not page aligned") as i64;
    }
  
    if rounded_length == 0 {
        return 0;
    }
    else {
        let Some((page, count)) = vmmap.calculate_page_range(addr as u64, rounded_length) else {
            return syscall_error(Errno::ENOMEM, "mprotect", "address range outside cage") as i64;
        };
        if vmmap.overlaps_runtime_reservation(page, count) {
            return syscall_error(Errno::EINVAL, "mprotect", "runtime-reserved address range") as i64;
        }
        if !vmmap.check_existing_mapping(page, count, PROT_NONE) {
            return syscall_error(Errno::ENOMEM, "mprotect", "address range is not mapped") as i64;
        }
    }

    let ret = runtime_memory_call(
        cageid,
        MPROTECT_SYSCALL,
        [addr as u64, rounded_length as u64, prot as u64, 0, 0, 0],
    );
    if ret < 0 {
        return ret;
    }

    // Update vmmap to reflect the new protection flags
    // Skip if length is zero (no pages to update) — Linux treats len=0 as a no-op
    if rounded_length > 0 {
        let page = vmmap.sys_to_page_num(addr as usize);
        vmmap.change_prot(page, rounded_length >> PAGESHIFT, prot);
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/madvise.2.html
///
/// Stub implementation: madvise is purely advisory, so we don't act on any of
/// the hints and always report success.
///
/// ## Returns:
///     - 0 always
pub extern "C" fn madvise_syscall(
    _cageid: u64,
    _addr: u64,
    _addr_cageid: u64,
    _len: u64,
    _len_cageid: u64,
    _advice: u64,
    _advice_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "madvise_syscall"
        );
    }

    0
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/ioctl.2.html
///
/// Linux `ioctl()` syscall manipulates the underlying device parameters of special files.
/// In particular, many operating characteristics of character special files (e.g., terminals)
/// may be controlled with ioctl() operations. The argument fd must be an open file descriptor.
///
/// ## Arguments:
///     - cageid: current cage identifier
///     - vfd_arg: virtual file descriptor (must be an open file descriptor)
///     - vfd_cageid: cage ID for vfd argument validation
///     - req_arg: device-dependent operation code
///     - req_cageid: cage ID for req argument validation
///     - ptrunion_arg: pointer to memory (untyped pointer, traditionally char *argp)
///     - ptrunion_cageid: cage ID for ptrunion argument validation
///     - arg4, arg4_cageid: unused argument and its cage ID
///     - arg5, arg5_cageid: unused argument and its cage ID
///     - arg6, arg6_cageid: unused argument and its cage ID
///
/// ## Returns:
///     - Usually, on success zero is returned. A few ioctl() operations use the return value
///       as an output parameter and return a nonnegative value on success.
///     - On error, -1 is returned, and errno is set to indicate the error.
pub extern "C" fn ioctl_syscall(
    cageid: u64,
    vfd_arg: u64,
    _vfd_cageid: u64,
    req_arg: u64,
    req_cageid: u64,
    ptrunion_arg: u64,
    _ptrunion_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion
    let ptrunion = ptrunion_arg as *mut u8;
    let req = sc_convert_sysarg_to_u32(req_arg, req_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "ioctl_syscall"
        );
    }

    // handle FIOCLEX, set close_on_exec flag for the file descriptor
    if req as u64 == FIOCLEX as u64 {
        let ret = match fdtables::set_cloexec(cageid, vfd_arg, true) {
            Ok(_) => 0,
            Err(_) => syscall_error(Errno::EBADF, "ioctl", "Bad File Descriptor"),
        };

        return (ret) as i64;
    }

    // Besides FIOCLEX, we only support FIONBIO, FIOASYNC, FIONREAD, and TIOCGWINSZ right now.
    // Other requests are never forwarded to the host; they fail with ENOTTY, the kernel's
    // error for requests that do not apply to the object (e.g. TCGETS from isatty()).
    if req != FIONBIO && req != FIOASYNC && req != FIONREAD && req != TIOCGWINSZ {
        lind_log!("unsupported ioctl request {:#x} on fd {}", req, vfd_arg);
        return syscall_error(Errno::ENOTTY, "ioctl", "unsupported ioctl request") as i64;
    }

    let wrappedvfd = fdtables::translate_virtual_fd(cageid, vfd_arg);
    if wrappedvfd.is_err() {
        return (syscall_error(Errno::EBADF, "ioctl", "Bad File Descriptor")) as i64;
    }

    let vfd = wrappedvfd.unwrap();

    let ret = unsafe {
        libc::ioctl(
            vfd.underfd as i32,
            req as libc::Ioctl,
            ptrunion as *mut c_void,
        )
    };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "ioctl")) as i64;
    }
    return (ret) as i64;
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/flock.2.html
///
/// `Flock()` syscall applies or removes an advisory lock on an open file. We first translate the virtual file descriptor to the
/// corresponding kernel file descriptor, then convert the operation flags from cage memory before invoking
/// the kernel's `libc::flock()` function.
///
/// ## Arguments:
///     This call will have one cageid indicating the current cage, and several regular arguments similar to Linux:
///     - cageid: current cage identifier
///     - vfd_arg: the virtual file descriptor from the RawPOSIX environment
///     - vfd_cageid: cage ID for vfd argument validation
///     - op_arg: operation flags (LOCK_SH, LOCK_EX, LOCK_UN, optionally ORed with LOCK_NB)
///     - op_cageid: cage ID for op argument validation
///     - arg3, arg3_cageid: unused argument and its cage ID
///     - arg4, arg4_cageid: unused argument and its cage ID
///     - arg5, arg5_cageid: unused argument and its cage ID
///     - arg6, arg6_cageid: unused argument and its cage ID
///
/// ## Returns:
///     - 0 on success
///     - -1 on error, with errno set to indicate the error (EBADF, EINTR, EINVAL, ENOLCK, EWOULDBLOCK)
pub extern "C" fn flock_syscall(
    cageid: u64,
    vfd_arg: u64,
    vfd_cageid: u64,
    op_arg: u64,
    op_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let kernel_fd = convert_fd_to_host(vfd_arg, vfd_cageid, cageid);
    // Return error
    if kernel_fd < 0 {
        return (handle_errno(-kernel_fd, "flock")) as i64;
    }

    let op = sc_convert_sysarg_to_i32(op_arg, op_cageid, cageid);

    // Validate unused arguments
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "flock_syscall"
        );
    }

    // Validate operation flags
    let valid_ops = libc::LOCK_SH | libc::LOCK_EX | libc::LOCK_UN | libc::LOCK_NB;
    if op & !valid_ops != 0 {
        return (syscall_error(Errno::EINVAL, "flock", "Invalid operation flags")) as i64;
    }

    // Ensure at least one primary operation is specified
    let primary_ops = libc::LOCK_SH | libc::LOCK_EX | libc::LOCK_UN;
    if op & primary_ops == 0 {
        return (syscall_error(Errno::EINVAL, "flock", "No primary operation specified")) as i64;
    }

    let ret = unsafe { libc::flock(kernel_fd, op) };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "flock")) as i64;
    }

    (ret) as i64
}

/// Linux reference: https://man7.org/linux/man-pages/man2/shmget.2.html
///
/// shmget checks whether a shared memory key already exists, and either returns the existing
/// segment ID or creates a new segment (after validating flags and size) before registering
/// it in the metadata tables.
///
/// 1. **Convert arguments**  
///    - Convert `key_arg`, `size_arg`, and `shmflg_arg` into native types,
///      while validating `arg4`–`arg6` are unused.
///
/// 2. **Special case: IPC_PRIVATE**  
///    - Return `ENOENT` since `IPC_PRIVATE` segments are not supported yet.
///
/// 3. **Check if key exists**  
///    - If the key already exists in `shmkeyidtable`:  
///       - If both `IPC_CREAT` and `IPC_EXCL` are set → error `EEXIST`.  
///       - Else return the existing `shmid`.
///
/// 4. **Key does not exist**  
///    - If `IPC_CREAT` not set → error `ENOENT`.  
///    - Validate `size` against `SHMMIN` and `SHMMAX`.  
///    - Allocate new `shmid` via `new_keyid()`.  
///    - Insert into `shmkeyidtable`.  
///    - Create a new shared memory segment with owner `cageid`, default `uid/gid`,
///      and mode = lowest 9 bits of `shmflg`.  
///    - Insert segment into `shmtable`.
///
/// ## Arguments
/// * `cageid`       – The ID of the calling cage, used for ownership and validation.
/// * `key_arg`      – The key used to identify the shared memory segment (raw u64).
/// * `key_cageid`   – The cage ID associated with `key_arg` for validation.
/// * `size_arg`     – The size (in bytes) of the requested segment (raw u64).
/// * `size_cageid`  – The cage ID associated with `size_arg`.
/// * `shmflg_arg`   – Flags controlling creation, permissions, and behavior (raw u64).
/// * `shmflg_cageid`– The cage ID associated with `shmflg_arg`.
///
/// ## Returns:
/// On success, it returns the segment ID; on failure, it returns an appropriate error code.
pub extern "C" fn shmget_syscall(
    cageid: u64,
    key_arg: u64,
    key_cageid: u64,
    size_arg: u64,
    size_cageid: u64,
    shmflg_arg: u64,
    shmflg_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let key = sc_convert_sysarg_to_i32(key_arg, key_cageid, cageid);
    let size = sc_convert_sysarg_to_usize(size_arg, size_cageid, cageid);
    let shmflg = sc_convert_sysarg_to_i32(shmflg_arg, shmflg_cageid, cageid);
    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "shmget_syscall"
        );
    }

    if key == IPC_PRIVATE {
        lind_debug_panic!("shmget key IPC_PRIVATE is not allowed in Lind");
    }
    let shmid: i32;
    let metadata = &SHM_METADATA;

    // The size of the segment should be rounded up to a multiple of pages
    let Some(rounded_size) = size.checked_next_multiple_of(PAGESIZE as usize) else {
        return syscall_error(Errno::EINVAL, "shmget", "length overflow") as i64;
    };

    match metadata.shmkeyidtable.entry(key) {
        Occupied(occupied) => {
            if (IPC_CREAT | IPC_EXCL) == (shmflg & (IPC_CREAT | IPC_EXCL)) {
                return (syscall_error(
                    Errno::EEXIST,
                    "shmget",
                    "key already exists and IPC_CREAT and IPC_EXCL were used",
                )) as i64;
            }
            shmid = *occupied.get();
        }
        Vacant(vacant) => {
            if 0 == (shmflg & IPC_CREAT) {
                return (syscall_error(
                    Errno::ENOENT,
                    "shmget",
                    "tried to use a key that did not exist, and IPC_CREAT was not specified",
                )) as i64;
            }

            if (rounded_size as u32) < SHMMIN || (rounded_size as u32) > SHMMAX {
                return (syscall_error(
                    Errno::EINVAL,
                    "shmget",
                    "Size is less than SHMMIN or more than SHMMAX",
                )) as i64;
            }

            shmid = metadata.new_keyid();
            vacant.insert(shmid);
            let mode = (shmflg & 0x1FF) as u16; // mode is 9 least signficant bits of shmflag, even if we dont really do anything with them

            let segment = new_shm_segment(
                key,
                rounded_size,
                cageid as u32,
                DEFAULT_UID,
                DEFAULT_GID,
                mode,
            );
            metadata.shmtable.insert(shmid, segment);
        }
    };
    (shmid) as i64 // return the shmid
}

/// Linux reference: https://man7.org/linux/man-pages/man3/shmat.3p.html
///
/// Handles the shmat syscall by mapping shared memory segments into the cage's address space.
/// This function manages the attachment of shared memory segments by updating the cage's vmmap
/// and handling the raw shmat helpers.
///
/// 1) **Parse & validate args**
///    - Decode `shmid`, `shmaddr`, `shmflg`; ensure `arg4..arg6` are truly unused (panic if not).
/// 2) **Resolve access mode**
///    - If `SHM_RDONLY` set → `prot = PROT_READ`; otherwise `prot = PROT_READ|PROT_WRITE`.
/// 3) **Lookup segment length**
///    - `get_shm_length(shmid)` → error `EINVAL` if unknown segment.
/// 4) **Validate alignment & sizes**
///    - `shmaddr` must be page-aligned (error `EINVAL` if not).
///    - Round segment length up to page size.
/// 5) **Choose placement in vmmap**
///    - If `shmaddr == 0` → `find_map_space(pages, align=1)`.
///    - Else           → `find_map_space_with_hint(pages, align=1, hint=shmaddr)`.
///    - No fit → error `ENOMEM`.
/// 6) **Translate to system address**
///    - Convert chosen user address to system address via `vmmap.user_to_sys`.
/// 7) **Perform attach in the backend**
///    - Call `shmat_helper(cageid, sysaddr, shmflg, shmid)`.
///    - Must return the same user address; mismatch to panic.
/// 8) **Record mapping**
///    - Add a `vmmap` entry with `backing = SharedMemory(shmid)`,
///      `prot` and `maxprot = prot`, length in pages, offset 0, `len` as filelen.
///
/// # Arguments
/// * `cageid` - The cage ID that is performing the shmat operation
/// * `addr` - The requested address to attach the shared memory segment (can be null)
/// * `prot` - The memory protection flags for the mapping
/// * `shmflag` - Flags controlling the shared memory attachment behavior
/// * `shmid` - The ID of the shared memory segment to attach
///
/// # Returns
/// * `u32` - The address where the shared memory segment was attached, or an error code
///
/// # Errors
/// * `EINVAL` - If the provided address is not page-aligned
/// * `ENOMEM` - If there is insufficient memory to complete the attachment
pub extern "C" fn shmat_syscall(
    cageid: u64,
    shmid_arg: u64,
    shmid_cageid: u64,
    shmaddr_arg: u64,
    shmaddr_cageid: u64,
    shmflg_arg: u64,
    shmflg_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let shmid = sc_convert_sysarg_to_i32(shmid_arg, shmid_cageid, cageid);
    let mut useraddr = {
        if shmaddr_arg == 0 {
            0
        } else {
            sc_convert_sysarg_to_usize(shmaddr_arg, shmaddr_cageid, cageid)
        }
    };
    let shmflag = sc_convert_sysarg_to_i32(shmflg_arg, shmflg_cageid, cageid);
    let mut prot = 0;
    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "shmat_syscall"
        );
    }

    // Get the cage reference.
    let cage = get_cage(cageid).unwrap();
    if cage.runtime_type.load(Ordering::Acquire) == RUNTIME_TYPE_LFI {
        return syscall_error(Errno::ENOSYS, "shmat", "LFI shared mappings are unsupported") as i64;
    }

    // If SHM_RDONLY is set in shmflag, then use read-only protection,
    // otherwise default to read–write.
    prot = if shmflag & SHM_RDONLY != 0 {
        PROT_READ
    } else {
        PROT_READ | PROT_WRITE
    };
    let len = match get_shm_length(shmid) {
        Some(l) => l,
        None => return (syscall_error(Errno::EINVAL, "shmat", "invalid shmid")) as i64,
    };

    // Check that the provided address is page aligned.
    if !useraddr.is_multiple_of(PAGESIZE as usize) {
        return (syscall_error(Errno::EINVAL, "shmat", "address is not aligned")) as i64;
    }

    // Round up the length to a multiple of the page size.
    let Some(rounded_length) = len.checked_next_multiple_of(PAGESIZE as usize) else {
        return syscall_error(Errno::EINVAL, "shmat", "length overflow") as i64;
    };

    // Initialize the user address from the provided address pointer.
    // If addr is null (0), we need to allocate memory space from the virtual memory map (vmmap).
    let mut vmmap = cage.vmmap.write();
    let result;
    if useraddr == 0 {
        // Allocate a suitable space in the virtual memory map for the shared memory segment
        // based on the rounded length of the segment.
        result = vmmap.find_map_space(rounded_length >> PAGESHIFT, 1);
    } else {
        // Use the user-specified address as a hint to find an appropriate memory address
        // for the shared memory segment.
        if !vmmap.contains_user_range(useraddr, 1) {
            return syscall_error(Errno::EINVAL, "shmat", "hint outside cage") as i64;
        }
        result = vmmap.find_map_space_with_hint(
            rounded_length >> PAGESHIFT,
            1,
            vmmap.user_to_page_num(useraddr),
        );
    }
    if result.is_none() {
        // If no suitable memory space is found, return an error indicating insufficient memory.
        return (syscall_error(Errno::ENOMEM, "shmat", "no memory") as i32) as i64;
    }
    let space = result.unwrap();

    // Update the user address to the start of the allocated memory space.
    useraddr = vmmap.page_num_to_user(space.start());
    if !vmmap.contains_user_range(useraddr, rounded_length) {
        return syscall_error(Errno::EINVAL, "shmat", "address range outside cage") as i64;
    }

    // Convert the user address to the corresponding system address for the shared memory segment.
    let sysaddr = vmmap.user_to_sys(useraddr);

    // Call the raw shmat helper to attach the shared memory segment.
    let result = shmat_helper(cageid, sysaddr as *mut u8, shmflag, shmid);

    // Check for error BEFORE sys_to_user conversion
    if is_mmap_error(result) {
        let errno = get_errno();
        return (handle_errno(errno, "shmat")) as i64;
    }

    let result = vmmap.sys_to_user(result);

    if result != useraddr {
        panic!("shmat did not attach at the expected address");
    }
    let backing = MemoryBackingType::SharedMemory(shmid as u64);
    let maxprot = prot;
    let page_num = vmmap.user_to_page_num(useraddr);
    vmmap
        .add_entry_with_overwrite(
            page_num,
            rounded_length >> PAGESHIFT,
            prot,
            maxprot,
            0,
            backing,
            0,
            len as i64,
            cageid,
        )
        .expect("shmat: failed to add vmmap entry");

    useraddr as i64
}

/// Linux reference: https://man7.org/linux/man-pages/man3/shmdt.3p.html
///
/// `shmdt_syscall`, interacting with the `vmmap` structure.
///
/// This function processes the `shmdt_syscall` by updating the `vmmap` entries and managing
/// the shared memory detachment operation. It performs address validation, converts user
/// addresses to system addresses, and updates the virtual memory mappings accordingly.
///
/// 1) **Parse & validate args**
///    - Decode `shmaddr`; ensure `arg2..arg6` are unused (panic if not).
/// 2) **Validate alignment**
///    - `shmaddr` must be page-aligned (error `EINVAL` if not).
/// 3) **Translate to system address**
///    - `vmmap.user_to_sys(shmaddr)` to get the underlying system pointer.
/// 4) **Perform detach in the backend**
///    - `shmdt_helper(cageid, sysaddr)` → returns detached length (bytes) or negative errno.
/// 5) **Remove mapping from vmmap**
///    - Remove `length >> PAGESHIFT` pages starting at `shmaddr >> PAGESHIFT`.
///
/// # Arguments
/// * `cageid` - Identifier of the cage that calls the `shmdt`
/// * `addr` - Starting address of the shared memory region to detach
///
/// # Returns
/// * `i32` - 0 for success and negative errno for failure
pub extern "C" fn shmdt_syscall(
    cageid: u64,
    shmaddr_arg: u64,
    shmaddr_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Wasm glibc supplies a host pointer. A relocated native cage supplies
    // the corresponding pointer in its original guest mapping.
    let cage = get_cage(cageid).unwrap();
    let sysaddr = cage.vmmap.read().guest_ptr_to_sys(shmaddr_arg as usize);

    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "shmdt_syscall"
        );
    }

    // Check that the provided address is aligned on a page boundary.
    if sysaddr & (PAGESIZE as usize - 1) != 0 {
        return (syscall_error(Errno::EINVAL, "shmdt", "address is not aligned")) as i64;
    }

    // Call shmdt_helper which returns length of the detached segment.
    // Pass the host address directly - rev_shm stores host addresses from shmat.
    let length = shmdt_helper(cageid, sysaddr as *mut u8);
    if length < 0 {
        return (length) as i64;
    }

    // Remove the mapping from the vmmap.
    // Convert sys address back to user address for vmmap bookkeeping.
    let mut vmmap = cage.vmmap.write();
    let page_num = vmmap.sys_to_page_num(sysaddr);
    vmmap
        .remove_entry(page_num, (length as usize) >> PAGESHIFT)
        .expect("shmdt: remove_entry failed");

    0
}

// Linux wasm32 uses 32-bit words for size and attachment count and pairs
// of 32-bit words for each timestamp.
#[repr(C)]
struct WasmShmidDs {
    perm: IpcPermStruct,
    size: u32,
    atime: [u32; 2],
    dtime: [u32; 2],
    ctime: [u32; 2],
    cpid: u32,
    lpid: u32,
    nattch: u32,
    reserved: [u32; 2],
}

fn shmid_stat_bytes(abi: cage::AbiDescriptor, info: &ShmidsStruct) -> Vec<u8> {
    use std::mem::{offset_of, size_of};

    let (size, perm, segsz, atime, dtime, ctime, cpid, lpid, nattch) = match abi {
        cage::AbiDescriptor::Wasm32 => (
            size_of::<WasmShmidDs>(),
            offset_of!(WasmShmidDs, perm),
            offset_of!(WasmShmidDs, size),
            offset_of!(WasmShmidDs, atime),
            offset_of!(WasmShmidDs, dtime),
            offset_of!(WasmShmidDs, ctime),
            offset_of!(WasmShmidDs, cpid),
            offset_of!(WasmShmidDs, lpid),
            offset_of!(WasmShmidDs, nattch),
        ),
        cage::AbiDescriptor::LinuxX86_64 => (
            size_of::<libc::shmid_ds>(),
            offset_of!(libc::shmid_ds, shm_perm),
            offset_of!(libc::shmid_ds, shm_segsz),
            offset_of!(libc::shmid_ds, shm_atime),
            offset_of!(libc::shmid_ds, shm_dtime),
            offset_of!(libc::shmid_ds, shm_ctime),
            offset_of!(libc::shmid_ds, shm_cpid),
            offset_of!(libc::shmid_ds, shm_lpid),
            offset_of!(libc::shmid_ds, shm_nattch),
        ),
    };
    let mut bytes = vec![0; size];
    macro_rules! put {
        ($offset:expr, $value:expr) => {{
            let value = $value.to_le_bytes();
            bytes[$offset..$offset + value.len()].copy_from_slice(&value);
        }};
    }
    let p = &info.shm_perm;
    put!(perm + offset_of!(IpcPermStruct, __key), p.__key);
    put!(perm + offset_of!(IpcPermStruct, uid), p.uid);
    put!(perm + offset_of!(IpcPermStruct, gid), p.gid);
    put!(perm + offset_of!(IpcPermStruct, cuid), p.cuid);
    put!(perm + offset_of!(IpcPermStruct, cgid), p.cgid);
    put!(perm + offset_of!(IpcPermStruct, mode), u32::from(p.mode));
    put!(perm + offset_of!(IpcPermStruct, __seq), p.__seq);
    match abi {
        cage::AbiDescriptor::Wasm32 => {
            put!(segsz, info.shm_segsz);
            put!(nattch, info.shm_nattch);
        }
        cage::AbiDescriptor::LinuxX86_64 => {
            put!(segsz, u64::from(info.shm_segsz));
            put!(nattch, u64::from(info.shm_nattch));
        }
    }
    put!(atime, info.shm_atime as i64);
    put!(dtime, info.shm_dtime as i64);
    put!(ctime, info.shm_ctime as i64);
    put!(cpid, info.shm_cpid);
    put!(lpid, info.shm_lpid);
    bytes
}

/// Linux reference: https://man7.org/linux/man-pages/man3/shmctl.3p.html
///
/// It converts and validates the `shmid`, `cmd`, and optional `buf` arguments, enforces that unused
/// arguments are truly unused (panicking on unexpected values), and then applies
/// the requested control operation: `IPC_STAT` copies the segment’s metadata
/// (`shminfo`) into the caller-provided buffer, and `IPC_RMID` marks the segment
/// for removal (setting `SHM_DEST`) and deletes it immediately if there are no
/// attachments, also clearing the key to id mapping.
///
/// 1) **Parse & validate args**
///    - Decode `shmid`, `cmd`, and optional `buf` pointer; ensure `arg4..arg6` unused (panic if not).
/// 2) **Locate segment**
///    - Lookup `shmid` in `shmtable`; if not found → error `EINVAL`.
/// 3) **Dispatch by `cmd`**
///    - `IPC_STAT`: copy `segment.shminfo` into caller’s `*buf`.
///    - `IPC_RMID`: mark for removal (`segment.rmid = true`, set `SHM_DEST` in mode).
///        * If `shm_nattch == 0`, remove the segment immediately and clear the key→id mapping.
///    - Otherwise: error `EINVAL` (unsupported command).
///
/// ## Arguments
/// * `cageid`        – The ID of the calling cage, used for ownership and validation.
/// * `shmid_arg`     – Shared memory segment ID (raw u64).
/// * `shmid_cageid`  – Cage ID associated with `shmid_arg`, used for validation.
/// * `cmd_arg`       – Control command (e.g., `IPC_STAT`, `IPC_RMID`) (raw u64).
/// * `cmd_cageid`    – Cage ID associated with `cmd_arg`.
/// * `buf_arg`       – Pointer to a buffer (struct shmid_ds) used for returning or
///                     updating segment info, depending on the command.
/// * `buf_cageid`    – Cage ID associated with `buf_arg`.
///
/// ## Returns:
/// On invalid identifiers or
/// unsupported commands, it returns `-EINVAL` via `syscall_error`; on success,
/// returns `0`.
pub extern "C" fn shmctl_syscall(
    cageid: u64,
    shmid_arg: u64,
    shmid_cageid: u64,
    cmd_arg: u64,
    cmd_cageid: u64,
    buf_arg: u64,
    buf_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let shmid = sc_convert_sysarg_to_i32(shmid_arg, shmid_cageid, cageid);
    let cmd = sc_convert_sysarg_to_i32(cmd_arg, cmd_cageid, cageid);
    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "shmctl_syscall"
        );
    }

    let metadata = &SHM_METADATA;

    if let Some(mut segment) = metadata.shmtable.get_mut(&shmid) {
        match cmd {
            IPC_STAT => {
                let info = segment.shminfo;
                drop(segment);
                let Some(runtime) = cage::cage_runtime(cageid) else {
                    return syscall_error(Errno::ENODEV, "shmctl", "Cage runtime not registered") as i64;
                };
                let abi = match runtime.get_cage_abi(cageid) {
                    Ok(abi) => abi,
                    Err(error) => {
                        eprintln!("shmctl: cannot determine cage {cageid} ABI: {error:?}");
                        return syscall_error(Errno::EINVAL, "shmctl", "Unknown cage ABI") as i64;
                    }
                };
                let bytes = shmid_stat_bytes(abi, &info);
                if let Err(errno) = cage::memory::copy_to_cage(buf_cageid, buf_arg, &bytes) {
                    return syscall_error(errno, "shmctl", "Cannot write segment metadata") as i64;
                }
            }
            IPC_RMID => {
                segment.rmid = true;
                segment.shminfo.shm_perm.mode |= SHM_DEST as u16;
                if segment.shminfo.shm_nattch == 0 {
                    let key = segment.key;
                    drop(segment);
                    metadata.shmtable.remove(&shmid);
                    metadata.shmkeyidtable.remove(&key);
                }
            }
            _ => {
                return (syscall_error(
                    Errno::EINVAL,
                    "shmctl",
                    "Arguments provided do not match implemented parameters",
                )) as i64;
            }
        }
    } else {
        return (syscall_error(Errno::EINVAL, "shmctl", "Invalid identifier")) as i64;
    }

    0 //shmctl has succeeded!
}

/// Linux reference: https://man7.org/linux/man-pages/man2/getrandom.2.html
///
/// Implements the `getrandom(2)` syscall for a cage. This wrapper converts and
/// validates all caller-provided arguments, resolves the user buffer pointer into
/// a host pointer, enforces cage-ownership consistency, and then directly invokes
/// the host kernel’s `SYS_getrandom` via `syscall()`. Any error from the host is
/// converted into a cage-appropriate errno using `handle_errno`.
///
/// 1) **Parse & validate args**
///    - `buf_arg` is interpreted as a user pointer and converted to a host pointer
///      using `sc_convert_uaddr_to_host`, ensuring it belongs to `cageid`.
///    - `buflen_arg` and `flags_arg` are converted to 32-bit values via
///      `sc_convert_sysarg_to_u32`, validating cage ownership and rejecting
///      malformed arguments.
///    - Unused arguments `arg4..arg6` must be zero; if not, they cause a panic
///      (enforcing a strict syscall ABI).
///
/// 2) **Invoke host syscall**
///    - Calls `syscall(SYS_getrandom, buf, buflen, flags)` unsafely to request
///      random bytes from the host kernel.
///    - On negative return, retrieves `errno` using `get_errno()` and converts it
///      to a standardized cage-side error with `handle_errno`.
///
/// 3) **Return value**
///    - On success, returns the number of random bytes written (0 ≤ n ≤ buflen).
///    - On failure, returns a negative errno (`-EINTR`, `-EAGAIN`, `-EINVAL`, etc.).
///
/// ## Arguments
/// * `cageid`            – Cage issuing the syscall; used to validate all arguments.
/// * `buf_arg`           – Raw user pointer to the destination buffer.
/// * `buf_arg_cageid`    – Cage ID associated with `buf_arg`.
/// * `buflen_arg`        – Number of random bytes requested (raw u64).
/// * `buflen_arg_cageid` – Cage ID associated with `buflen_arg`.
/// * `flags_arg`         – `getrandom` flags (e.g., `GRND_NONBLOCK`) as raw u64.
/// * `flags_arg_cageid`  – Cage ID associated with `flags_arg`.
/// * `arg4..arg6`        – Unused placeholder arguments for syscall ABI; must be zero.
/// * `arg4_cageid..arg6_cageid` – Cage IDs for unused arguments; checked but unused.
///
/// ## Returns
/// On success: number of bytes written (positive `i32`).  
/// On failure: a negative errno from `handle_errno`.
pub extern "C" fn getrandom_syscall(
    cageid: u64,
    buf_arg: u64,
    _buf_arg_cageid: u64,
    buflen_arg: u64,
    buflen_arg_cageid: u64,
    flags_arg: u64,
    flags_arg_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let buf = buf_arg;
    let buflen = sc_convert_sysarg_to_u32(buflen_arg, buflen_arg_cageid, cageid);
    let flags = sc_convert_sysarg_to_u32(flags_arg, flags_arg_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getrandom_syscall"
        );
    }

    let ret = unsafe { getrandom(buf as *mut c_void, buflen.try_into().unwrap(), flags) as i64 };
    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "getrandom")) as i64;
    }
    // For 32 bit systems, the return value should be truncated to i32.
    // For WASM this happens in src/glibc/sysdeps/unix/sysv/linux/getrandom.c
    ret
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/symlink.2.html
///
/// Creates a symbolic link at `linkpath` that points to `target`.
///
/// ## Arguments
/// * `cageid` – The ID of the calling cage.
/// * `target_arg` / `target_arg_cageid` – Pointer to the target path string.
/// * `linkpath_arg` / `linkpath_arg_cageid` – Pointer to the path where the
///   symbolic link should be created.
///
/// ## Returns
/// * `0` on success.
/// * Negative errno (`EEXIST`, `ENOENT`, `EFAULT`, etc.) on failure.
pub extern "C" fn symlink_syscall(
    cageid: u64,
    target_arg: u64,
    target_cageid: u64,
    linkpath_arg: u64,
    linkpath_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // The symlink target is stored as-is and should NOT be path-normalized.
    // Normalizing would resolve relative paths against cwd, but relative symlink
    // targets are meant to resolve relative to the symlink's location at dereference
    // time, not at creation time. So we use get_cstr directly instead of
    // sc_convert_path_to_host.
    let target = match get_cstr(target_arg) {
        Ok(path) => path,
        Err(_) => {
            return (syscall_error(Errno::EFAULT, "symlink", "target path conversion failed"))
                as i64
        }
    };

    // The linkpath is where the symlink is created, so it does need full path resolution.
    let linkpath = match sc_convert_path_to_host(linkpath_arg, linkpath_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "symlink", "linkpath conversion failed")) as i64,
    };

    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "symlink_syscall"
        );
    }

    let ret = unsafe { libc::symlink(target.as_ptr() as *const libc::c_char, linkpath.as_ptr()) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "symlink")) as i64;
    }

    (ret) as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/symlink.2.html
///
/// Creates a symbolic link at `linkpath` relative to `dirfd` that points to `target`.
/// This is the `dirfd`-relative variant of `symlink`.
///
/// If `dirfd` is `AT_FDCWD`, the call behaves identically to `symlink_syscall`,
/// resolving `linkpath` relative to the current working directory.
/// Otherwise, `linkpath` is resolved relative to the directory referred to by `dirfd`.
///
/// ## Arguments
/// * `cageid` – The ID of the calling cage.
/// * `target_arg` / `target_cageid` – Pointer to the target path string.
/// * `dirfd_arg` / `dirfd_cageid` – File descriptor of the directory to resolve
///   `linkpath` relative to, or `AT_FDCWD`.
/// * `linkpath_arg` / `linkpath_cageid` – Pointer to the path where the
///   symbolic link should be created, relative to `dirfd`.
///
/// ## Returns
/// * `0` on success.
/// * Negative errno (`EEXIST`, `ENOENT`, `EBADF`, `EFAULT`, etc.) on failure.
pub extern "C" fn symlinkat_syscall(
    cageid: u64,
    target_arg: u64,
    target_cageid: u64,
    dirfd_arg: u64,
    dirfd_cageid: u64,
    linkpath_arg: u64,
    linkpath_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // The symlink target is stored as-is and should NOT be path-normalized.
    // Normalizing would resolve relative paths against cwd, but relative symlink
    // targets are meant to resolve relative to the symlink's location at dereference
    // time, not at creation time. So we use get_cstr directly instead of
    // sc_convert_path_to_host.
    let target = match get_cstr(target_arg) {
        Ok(path) => path,
        Err(_) => {
            return (syscall_error(Errno::EFAULT, "symlinkat", "target path conversion failed"))
                as i64
        }
    };
    let virtual_fd = sc_convert_sysarg_to_i32(dirfd_arg, dirfd_cageid, cageid);

    // The linkpath is where the symlink is created, so it does need full path resolution.
    let linkpath = match sc_convert_path_to_host(linkpath_arg, linkpath_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "symlinkat", "linkpath conversion failed")) as i64,
    };

    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "symlinkat_syscall"
        );
    }

    let ret = if virtual_fd == libc::AT_FDCWD {
        unsafe { libc::symlink(target.as_ptr() as *const libc::c_char, linkpath.as_ptr()) }
    } else {
        let kernel_fd = convert_fd_to_host(virtual_fd as u64, dirfd_cageid, cageid);
        if kernel_fd < 0 {
            return (handle_errno(-kernel_fd, "symlinkat")) as i64;
        }

        // Use the raw (untranslated) linkpath here intentionally — sc_convert_path_to_host
        // resolves relative to CWD, but symlinkat interprets linkpath relative to dirfd.
        // The kernel handles that resolution, so we pass the original guest pointer.
        let raw_linkpath = match get_cstr(linkpath_arg) {
            Ok(p) => p,
            Err(_) => {
                return (syscall_error(Errno::EINVAL, "symlinkat", "invalid linkpath")) as i64
            }
        };

        unsafe {
            libc::symlinkat(
                target.as_ptr() as *const libc::c_char,
                kernel_fd,
                raw_linkpath.as_ptr() as *const c_char,
            )
        }
    };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "symlinkat")) as i64;
    }

    (ret) as i64
}

/// Linux reference: https://man7.org/linux/man-pages/man2/setxattr.2.html
///
/// Sets the value of an extended attribute identified by `name`
/// and associated with the given `path` in the filesystem.
///
/// ## Arguments:
/// * `cageid` - Cage identifier
/// * `path_arg` - Path to the file
/// * `path_cageid` - Cage ID for path
/// * `name_arg` - Name of the extended attribute
/// * `name_cageid` - Cage ID for name
/// * `value_arg` - Pointer to the value to set
/// * `value_cageid` - Cage ID for value
/// * `size_arg` - Size of the value
/// * `size_cageid` - Cage ID for size
/// * `flags_arg` - Flags for setxattr (e.g., XATTR_CREATE, XATTR_REPLACE)
/// * `flags_cageid` - Cage ID for flags
///
/// ## Returns:
/// On success, 0 is returned. On error, -1 is returned and errno is set appropriately.
pub extern "C" fn setxattr_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    name_arg: u64,
    name_cageid: u64,
    value_arg: u64,
    value_cageid: u64,
    size_arg: u64,
    size_cageid: u64,
    flags_arg: u64,
    flags_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion for path
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "setxattr", "path conversion failed")) as i64,
    };

    // Type conversion for name (attribute name, not a path - no path normalization needed)
    let name_str = match get_cstr(name_arg) {
        Ok(s) => s,
        Err(_) => {
            return (syscall_error(Errno::EFAULT, "setxattr", "name conversion failed")) as i64
        }
    };
    let name = match std::ffi::CString::new(name_str) {
        Ok(s) => s,
        Err(_) => {
            return (syscall_error(Errno::EINVAL, "setxattr", "name contains null byte")) as i64
        }
    };

    // Type conversion for value buffer
    let value = sc_convert_buf(value_arg, value_cageid, cageid) as *const libc::c_void;
    let size = sc_convert_sysarg_to_usize(size_arg, size_cageid, cageid);
    let flags = sc_convert_sysarg_to_i32(flags_arg, flags_cageid, cageid);

    // Validate unused arg
    if !sc_unusedarg(arg6, arg6_cageid) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "setxattr_syscall"
        );
    }

    // Call to kernel setxattr
    let ret = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value, size, flags) };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "setxattr")) as i64;
    }

    (ret) as i64
}

/// Linux reference: https://man7.org/linux/man-pages/man2/listxattr.2.html
///
/// Retrieves the list of extended attribute names associated with the given `path`.
///
/// ## Arguments:
/// * `cageid` - Cage identifier
/// * `path_arg` - Path to the file
/// * `path_cageid` - Cage ID for path
/// * `list_arg` - Pointer to buffer to store the list of attribute names
/// * `list_cageid` - Cage ID for list
/// * `size_arg` - Size of the buffer
/// * `size_cageid` - Cage ID for size
///
/// ## Returns:
/// On success, returns the size of the list of attribute names. If `list` is NULL and `size` is zero,
/// returns the size of the buffer needed to store the list.
/// On error, -1 is returned and errno is set appropriately.
pub extern "C" fn listxattr_syscall(
    cageid: u64,
    path_arg: u64,
    path_cageid: u64,
    list_arg: u64,
    list_cageid: u64,
    size_arg: u64,
    size_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Type conversion for path
    let path = match sc_convert_path_to_host(path_arg, path_cageid, cageid) {
        Ok(path) => path,
        Err(e) => return (syscall_error(e, "listxattr", "path conversion failed")) as i64,
    };

    // Type conversion for list buffer (may be NULL)
    let list = if list_arg == 0 {
        std::ptr::null_mut()
    } else {
        sc_convert_to_u8_mut(list_arg, list_cageid, cageid) as *mut libc::c_char
    };
    let size = sc_convert_sysarg_to_usize(size_arg, size_cageid, cageid);

    // Validate unused args
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "listxattr_syscall"
        );
    }

    // Call to kernel listxattr
    let ret = unsafe { libc::listxattr(path.as_ptr(), list, size) as i64 };

    if ret < 0 {
        let errno = get_errno();
        return (handle_errno(errno, "listxattr")) as i64;
    }

    // For 32 bit systems, the return value needs to be truncated to i32.
    ret
}
