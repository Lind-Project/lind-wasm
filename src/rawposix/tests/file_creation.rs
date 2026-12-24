use rawposix::syscall_table::SYSCALL_TABLE;
use std::ffi::CString;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::PathBuf;
use sysdefs::constants::lind_platform_const::{
    FDKIND_KERNEL, RUNTIME_TYPE_MPK, UNUSED_ARG, UNUSED_ID,
};
use sysdefs::constants::syscall_const::{CREAT_SYSCALL, MKNODAT_SYSCALL};

struct TestCage {
    id: u64,
    root: PathBuf,
}

impl TestCage {
    fn new() -> Self {
        sysdefs::constants::err_const::VERBOSE.get_or_init(|| 0);
        let id = cage::alloc_cage_id().unwrap();
        let root = PathBuf::from(format!(".file-creation-{}-{id}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        cage::add_cage(id, cage::Cage::new(id, id, root.clone(), RUNTIME_TYPE_MPK));
        fdtables::init_empty_cage(id);
        fdtables::register_close_handlers(
            FDKIND_KERNEL,
            fdtables::NULL_FUNC,
            rawposix::fs_calls::kernel_close,
        );
        cage::get_cage(id)
            .unwrap()
            .umask
            .store(0o077, std::sync::atomic::Ordering::Relaxed);
        Self { id, root }
    }

    fn call(&self, number: i32, args: &[u64]) -> i64 {
        let handler = SYSCALL_TABLE
            .iter()
            .find(|(n, _)| *n == number as u64)
            .unwrap()
            .1;
        let mut a = [UNUSED_ARG; 6];
        let mut owners = [UNUSED_ID; 6];
        a[..args.len()].copy_from_slice(args);
        owners[..args.len()].fill(self.id);
        handler(
            self.id, a[0], owners[0], a[1], owners[1], a[2], owners[2], a[3], owners[3], a[4],
            owners[4], a[5], owners[5],
        )
    }
}

impl Drop for TestCage {
    fn drop(&mut self) {
        fdtables::remove_cage_from_fdtable(self.id);
        cage::remove_cage(self.id);
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn creat_registers_a_write_only_fd_and_truncates_with_cage_umask() {
    let cage = TestCage::new();
    let path = c"created";
    let fd = cage.call(CREAT_SYSCALL, &[path.as_ptr() as u64, 0o666]);
    assert!(fd >= 0);
    let host_fd = fdtables::translate_virtual_fd(cage.id, fd as u64)
        .unwrap()
        .underfd as i32;
    assert_eq!(
        unsafe { libc::write(host_fd, c"data".as_ptr().cast(), 4) },
        4
    );
    let mut byte = 0u8;
    assert_eq!(
        unsafe { libc::read(host_fd, (&mut byte as *mut u8).cast(), 1) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EBADF)
    );
    fdtables::close_virtualfd(cage.id, fd as u64).unwrap();
    assert_eq!(
        std::fs::metadata(cage.root.join("created")).unwrap().len(),
        4
    );
    let fd = cage.call(CREAT_SYSCALL, &[path.as_ptr() as u64, 0o666]);
    assert!(fd >= 0);
    let metadata = std::fs::metadata(cage.root.join("created")).unwrap();
    assert_eq!(metadata.len(), 0);
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        cage.call(CREAT_SYSCALL, &[0, 0o600]),
        -(libc::EFAULT as i64)
    );
    assert_eq!(
        cage.call(CREAT_SYSCALL, &[c"missing/file".as_ptr() as u64, 0o600]),
        -(libc::ENOENT as i64)
    );
}

#[test]
fn mknodat_handles_cwd_dirfds_absolute_paths_and_errors() {
    let cage = TestCage::new();
    let regular = c"regular";
    let args = [
        libc::AT_FDCWD as u64,
        regular.as_ptr() as u64,
        (libc::S_IFREG | 0o666) as u64,
        0,
    ];
    assert_eq!(cage.call(MKNODAT_SYSCALL, &args), 0);
    let metadata = std::fs::metadata(cage.root.join("regular")).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(cage.call(MKNODAT_SYSCALL, &args), -(libc::EEXIST as i64));

    std::fs::create_dir(cage.root.join("sub")).unwrap();
    let sub = CString::new(cage.root.join("sub").to_str().unwrap()).unwrap();
    let host_fd = unsafe { libc::open(sub.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(host_fd >= 0);
    let dirfd =
        fdtables::get_unused_virtual_fd(cage.id, FDKIND_KERNEL, host_fd as u64, false, 0).unwrap();
    assert_eq!(
        cage.call(
            MKNODAT_SYSCALL,
            &[
                dirfd,
                c"fifo".as_ptr() as u64,
                (libc::S_IFIFO | 0o666) as u64,
                0
            ]
        ),
        0
    );
    let metadata = std::fs::metadata(cage.root.join("sub/fifo")).unwrap();
    assert!(metadata.file_type().is_fifo());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let absolute = CString::new(cage.root.join("absolute").to_str().unwrap()).unwrap();
    assert_eq!(
        cage.call(
            MKNODAT_SYSCALL,
            &[
                (-1i64) as u64,
                absolute.as_ptr() as u64,
                libc::S_IFREG as u64,
                0
            ]
        ),
        0
    );
    for (fd, path, errno) in [
        ((-1i64) as u64, regular.as_ptr() as u64, libc::EBADF),
        (libc::AT_FDCWD as u64, 0, libc::EFAULT),
        (libc::AT_FDCWD as u64, c"".as_ptr() as u64, libc::ENOENT),
        (
            libc::AT_FDCWD as u64,
            c"missing/file".as_ptr() as u64,
            libc::ENOENT,
        ),
    ] {
        assert_eq!(
            cage.call(MKNODAT_SYSCALL, &[fd, path, libc::S_IFREG as u64, 0]),
            -(errno as i64)
        );
    }
}
