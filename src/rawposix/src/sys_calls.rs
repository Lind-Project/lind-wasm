//! System syscalls implementation
//!
//! This module contains all system calls that are being emulated/faked in Lind.
use crate::fs_calls::kernel_close;
use cage::memory::vmmap::{VmmapOps, *};
use cage::signal::signal::{convert_signal_mask, lind_send_signal, signal_check_trigger};
use cage::{add_cage, encode_wait_status, get_cage, remove_cage, AbiDescriptor, Cage, ExitStatus, SignalAction};
use dashmap::DashMap;
use fdtables;
use libc::sched_yield;
use std::ffi::CString;
use std::sync::atomic::Ordering::*;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sysdefs::constants::err_const::{get_errno, handle_errno, syscall_error, Errno, VERBOSE};
use sysdefs::constants::fs_const::{STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO};
use sysdefs::constants::lind_platform_const::{
    MAX_CAGEID, MAX_LINEAR_MEMORY_SIZE, RAWPOSIX_CAGEID, UNUSED_ARG, UNUSED_ID, UNUSED_NAME,
    WASMTIME_CAGEID,
};
use sysdefs::constants::sys_const::{
    DEFAULT_GID, DEFAULT_UID, EXIT_SUCCESS, ITIMER_REAL, RLIMIT_AS, RLIMIT_CORE, RLIMIT_DATA,
    RLIMIT_NOFILE, RLIMIT_NPROC, RLIMIT_RSS, RLIMIT_STACK, SIGALRM, SIGCHLD, SIGKILL, SIGSTOP,
    SIG_BLOCK, SIG_SETMASK, SIG_UNBLOCK, WNOHANG,
};
use sysdefs::constants::syscall_const;
use sysdefs::data::fs_struct::{ITimerVal, Rlimit64};
use sysdefs::lind_debug_panic;
use sysdefs::{constants::sys_const, data::sys_struct};
use typemap::datatype_conversion::*;

struct AlarmState {
    generation: AtomicU64,
    deadline_unix_s: AtomicU64,
}

static ALARM_STATE: OnceLock<DashMap<u64, Arc<AlarmState>>> = OnceLock::new();

fn alarm_state_table() -> &'static DashMap<u64, Arc<AlarmState>> {
    ALARM_STATE.get_or_init(DashMap::new)
}

pub extern "C" fn uname_syscall(
    _cageid: u64,
    buf_arg: u64,
    _buf_cageid: u64,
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
        panic!("uname_syscall: unused arguments contain unexpected values -- security violation");
    }

    // Like gethostname, the buffer is already a host pointer.
    let ret = unsafe { libc::uname(buf_arg as *mut libc::utsname) };
    if ret < 0 {
        return handle_errno(get_errno(), "uname") as i64;
    }
    ret as i64
}


/// Reference to Linux: https://man7.org/linux/man-pages/man2/clone.2.html
/// Reference to Linux: https://man7.org/linux/man-pages/man2/fork.2.html
///
/// ## Unified clone handling
///
/// In Linux, both `fork` and `pthread_create` are implemented as special
/// cases of the `clone` syscall, distinguished by the presence of
/// `CLONE_VM`. RawPOSIX follows the same model and exposes a unified
/// `clone` entry point, but splits responsibility along abstraction
/// boundaries.
///
/// RawPOSIX is responsible for **Cage-level structure**, not instruction-level
/// execution or address-space manipulation. As a result, RawPOSIX only expands
/// the **fork-like subset** of `clone` (i.e., when `CLONE_VM` is *not* set).
///
/// After performing any required Cage-level setup, control is transferred
/// back to Wasmtime via the 3i dispatch mechanism, where both fork and
/// thread creation semantics are completed.
///
/// ## fork
///
/// We implement `fork` in user space because a Cage is not a host kernel process,
/// and its granularity does not align with the host kernel’s notion of processes.
/// Delegating directly to the kernel would not allow us to capture the Cage-level
/// semantics we need. Instead, this function performs the resource management that
/// `fork` implies in our model: duplicating the file descriptor table, cloning the
/// virtual memory map, and constructing a new Cage object that mirrors the parent’s
/// state. In this way, we preserve the familiar fork semantics while keeping control
/// at the Cage abstraction level.
///
/// Actual operations of the address space is handled by wasmtime when creating a new
/// instance for the child cage.
///
/// ## thread
///
/// When `CLONE_VM` *is* set, the operation corresponds to thread creation
/// (`pthread_create`). In this case, no new Cage is created. Threads share the same
/// Cage. Address space and execution context must be duplicated or adjusted within
/// the WebAssembly runtime.
///
/// ## vfork
///
/// `CLONE_VM | CLONE_VFORK` without `CLONE_THREAD` (native glibc's
/// `posix_spawn`) asks for a child process sharing the parent's memory, which
/// the runtimes cannot create yet. It is turned into a vfork-style fork: the
/// child gets a copy of the memory and the parent is held until the child execs
/// or exits. POSIX allows vfork to behave like fork; the only visible difference
/// is that memory writes by the child (e.g. `posix_spawn` reporting an exec
/// failure) do not reach the parent.
pub extern "C" fn fork_syscall(
    cageid: u64,
    clone_arg: u64,        // Child's cage id
    clone_arg_cageid: u64, // Child's cage id arguments cageid
    parent_tid: u64,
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
    // FIXME: Replace this manual byte conversion and cage::memory copy with a
    // Lind-IF-style fault-tolerant argument wrapper that handles the source
    // cage's address translation and access rules.
    let mut args = sys_struct::CloneArgStruct::default();
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (&mut args as *mut sys_struct::CloneArgStruct).cast::<u8>(),
            std::mem::size_of::<sys_struct::CloneArgStruct>(),
        )
    };
    if let Err(errno) = cage::memory::copy_from_cage(clone_arg_cageid, clone_arg, bytes) {
        return -(errno as i64);
    }
    // would check when `secure` flag has been set during compilation,
    // no-op by default
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "fork_syscall"
        );
    }

    // Determine clone semantics from flags.
    //
    // if CLONE_VM is set, we are creating a new thread (i.e. pthread_create)
    // otherwise, we are creating a process (i.e. fork)
    if args.flags & sys_const::CLONE_VFORK != 0
        && args.flags & sys_const::CLONE_VM != 0
        && args.flags & sys_const::CLONE_THREAD == 0
    {
        // Rewritten in the guest's clone_args too: the runtime reads the flags
        // from there when duplicating the thread.
        args.flags &= !sys_const::CLONE_VM;
        if let Err(errno) = cage::memory::copy_to_cage(clone_arg_cageid, clone_arg, &args.flags.to_ne_bytes()) {
            return -(errno as i64);
        }
    }
    let flags = args.flags;
    let isthread = flags & (sys_const::CLONE_VM);

    // Effective parent cage ID.
    let parent_cageid = cageid;
    let mut child_cageid = 0;

    // Fork path: create a new cage
    if isthread == 0 {
        // Allocate a fresh cage ID for the child.
        child_cageid = cage::alloc_cage_id().unwrap();

        // Duplicate the parent's file descriptor table.
        fdtables::copy_fdtable_for_cage(parent_cageid, child_cageid).unwrap();

        // Get the self cage
        let selfcage = get_cage(parent_cageid).unwrap();

        let mut cageobj = Cage::new(
            child_cageid,
            parent_cageid,
            (**selfcage.cwd.read()).clone(),
            selfcage.runtime_type.load(SeqCst),
        );
        *cageobj.umask.get_mut() = selfcage.umask.load(Relaxed);
        cageobj.signalhandler = selfcage.signalhandler.clone();

        // increment child counter for parent
        selfcage.child_num.fetch_add(1, SeqCst);

        // Register the new cage to global cage table
        add_cage(child_cageid, cageobj);

        // Copy the 3i handler table from parent to child.
        //
        // This ensures that the child process inherits all syscall
        // interposition and routing behavior, including RawPOSIX's
        // syscall implementation
        threei::copy_handler_table_to_cage(
            UNUSED_ARG,
            UNUSED_ARG,
            parent_cageid,
            child_cageid,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
        );
    }

    // Delegate to the boot clone shim via 3i (selfcageid = RawPOSIX_CAGEID,
    // targetcageid = WASMTIME_CAGEID, the cage hosting the runtime shims). The
    // shim duplicates the cage and the calling thread through the cage's
    // runtime and resumes execution in parent and child.
    //
    // The clone flags and the CLONE_PARENT_SETTID/CLONE_CHILD_SETTID
    // addresses are passed decoded, since the shim cannot dereference
    // `clone_arg` without the runtime's address translation.
    let result = threei::make_syscall(
        RAWPOSIX_CAGEID,
        syscall_const::CLONE3_SYSCALL as u64,
        UNUSED_NAME,
        WASMTIME_CAGEID,
        clone_arg,
        clone_arg_cageid,
        parent_cageid,
        parent_tid,
        child_cageid,
        UNUSED_ID,
        flags,
        UNUSED_ID,
        args.parent_tid,
        clone_arg_cageid,
        args.child_tid,
        clone_arg_cageid,
    );
    if result < 0 && child_cageid != 0 {
        rollback_fork(parent_cageid, child_cageid);
    }
    result
}

/// Roll back a child which failed before it could start executing.
pub fn rollback_fork(parent_cageid: u64, child_cageid: u64) {
    if get_cage(child_cageid).is_none() {
        return;
    }
    threei::handler_table::_rm_cage_from_handler(child_cageid);
    threei::remove_cage_runtime(child_cageid);
    fdtables::remove_cage_from_fdtable(child_cageid);
    cage::remove_cage(child_cageid);
    if let Some(parent) = get_cage(parent_cageid) {
        parent.child_num.fetch_sub(1, SeqCst);
    }
}

/// Reference to Linux: https://man7.org/linux/man-pages/man3/exec.3.html
///
/// In our implementation, Wasmtime is responsible for handling functionalities such as loading and executing
/// the new program, preserving process attributes, and resetting memory and the stack.
///
/// In RawPOSIX, the focus is on memory management inheritance and resource cleanup and release. Specifically,
/// RawPOSIX handles tasks such as clearing memory mappings, resetting shared memory, managing file descriptors
/// (closing or inheriting them based on the `should_cloexec` flag in fdtable), resetting semaphores, and
/// managing process attributes and threads (terminating unnecessary threads). This allows us to fully implement
/// the exec functionality while aligning with POSIX standards. Cage fields remained in exec():
/// cageid, cwd, parent, interval_timer
pub extern "C" fn exec_syscall(
    cageid: u64,
    path: u64,
    path_cageid: u64,
    argv: u64,
    argv_cageid: u64,
    envs: u64,
    envs_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // would check when `secure` flag has been set during compilation,
    // no-op by default
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "exec_syscall"
        );
    }

    threei::make_syscall(
        RAWPOSIX_CAGEID,
        syscall_const::EXEC_SYSCALL as u64,
        UNUSED_NAME,
        WASMTIME_CAGEID,
        path,
        cageid, // Pass cageid as the second argument to identify the execing cage in wasmtime
        argv,
        argv_cageid,
        envs,
        envs_cageid,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    )
}

/// Prepare Core's one-shot cleanup for a committed exec. The reservation
/// length must be nonzero and page-aligned.
pub fn exec_commit(cageid: u64, reservation_length: usize) -> impl FnOnce() + Send + Sync {
    assert!(
        reservation_length > 0
            && reservation_length % sysdefs::constants::fs_const::PAGESIZE as usize == 0
    );
    move || {
        fdtables::empty_fds_for_exec(cageid);

        let selfcage = get_cage(cageid).unwrap();
        selfcage.rev_shm.lock().clear();
        {
            let mut vmmap = selfcage.vmmap.write();
            vmmap.clear();
            vmmap.end_address = reservation_length >> sysdefs::constants::fs_const::PAGESHIFT;
            selfcage.is_initializing.store(true, SeqCst);
        }

        // Keep pending signals and epoch registrations across exec.
        selfcage.signalhandler.clear();
        selfcage.sigset.store(0, Relaxed);
        cage::reset_thread_ids(cageid);
    }
}

#[cfg(test)]
mod exec_commit_tests {
    use super::*;

    #[test]
    fn cleanup_is_deferred_and_preserves_pending_signals() {
        let id = cage::alloc_cage_id().unwrap();
        cage::add_cage(id, cage::Cage::new(id, id, "/".into(), 0));
        fdtables::init_empty_cage(id);
        let core = cage::get_cage(id).unwrap();
        core.finish_initialization();
        core.sigset.store(1, SeqCst);
        core.pending_signals.write().push(libc::SIGUSR1);
        core.signalhandler.insert(
            libc::SIGUSR1,
            SignalAction {
                sa_handler: 42,
                sa_mask: 0,
                sa_flags: 0,
                sa_restorer: 0,
            },
        );
        let size = 5usize << 30;

        drop(exec_commit(id, size));
        assert_eq!(core.sigset.load(SeqCst), 1);
        assert!(core.signalhandler.contains_key(&libc::SIGUSR1));
        assert!(!core.is_initializing.load(SeqCst));

        exec_commit(id, size)();
        assert_eq!(core.sigset.load(SeqCst), 0);
        assert!(core.signalhandler.is_empty());
        assert_eq!(*core.pending_signals.read(), vec![libc::SIGUSR1]);
        assert!(core.is_initializing.load(SeqCst));
        assert_eq!(
            core.vmmap.read().end_address,
            size >> sysdefs::constants::fs_const::PAGESHIFT
        );

        fdtables::remove_cage_from_fdtable(id);
        cage::remove_cage(id);
    }
}

/// Reference to Linux: https://man7.org/linux/man-pages/man3/exit.3.html
/// Syscall 60 — exit the calling thread only.
///
/// Used by start_thread (pthread_create.c) when a non-main thread returns
/// from its thread function.  Does NOT initiate cage-wide shutdown — that
/// is exit_group's job (syscall 231).
/// See also: exit_group_syscall (syscall 231).
pub extern "C" fn exit_syscall(
    cageid: u64,
    status_arg: u64,
    status_cageid: u64,
    tid: u64,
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
    // would check when `secure` flag has been set during compilation,
    // no-op by default
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "exit_syscall"
        );
    }

    let _status = sc_convert_sysarg_to_i32(status_arg, status_cageid, cageid);

    // Thread-only exit: trigger asyncify unwind for this thread only.
    // Do NOT call cage_record_exit_status here — SYS_exit is only called by
    // non-main threads when their thread function returns (glibc start_thread),
    // and a thread's individual exit code does not determine the cage's
    // process-level exit status.  Calling it here would race with and
    // overwrite the exit_group(1) recorded by e.g. the faulthandler thread,
    // causing the cage to exit with code 0 instead of 1.

    // Call wasmtime to trigger asyncify unwind for this thread.
    // The runtime retires the thread with Core's ThreadExited (finalizes if last).
    threei::make_syscall(
        RAWPOSIX_CAGEID,
        syscall_const::EXIT_SYSCALL as u64,
        UNUSED_NAME,
        WASMTIME_CAGEID,
        status_arg,
        cageid,
        tid,
        UNUSED_ARG, // is_last_thread: determined dynamically in OnCalledAction
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    )
}

/// Syscall 231 — exit_group: terminate all threads in the cage.
///
/// Called by glibc exit() after running atexit handlers and flushing stdio.
/// Kills all other threads via epoch, then exits the calling thread.
pub extern "C" fn exit_group_syscall(
    cageid: u64,
    status_arg: u64,
    status_cageid: u64,
    tid: u64,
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
    // would check when `secure` flag has been set during compilation,
    // no-op by default
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "exit_group_syscall"
        );
    }

    let status = sc_convert_sysarg_to_i32(status_arg, status_cageid, cageid);

    // Only the first thread to win the CAS initiates cage shutdown.
    // Other threads just fall through and will be killed via epoch_kill_all.
    if cage::signal::signal::try_initiate_exit_group(cageid, ExitStatus::Exited(status)) {
        if let Some(c) = cage::get_cage(cageid) {
            c.is_dead.store(true, std::sync::atomic::Ordering::Release);
        }

        // Mark cage as exiting BEFORE epoch_kill_all — killed threads
        // wake up and may make syscalls; EXITING_TABLE must be set so
        // make_syscall returns -ESRCH instead of dispatching.
        //
        // TODO: this cleanup (EXITING_TABLE insert, epoch_kill_all,
        // _rm_grate_from_handler) should be moved into
        // trigger_harsh_cage_exit / harsh_cage_exit so all exit paths
        // go through a single cage teardown sequence.  We currently
        // inline it here because trigger_harsh_cage_exit dispatches
        // harsh_cage_exit through the grate chain, which causes
        // additional syscall traffic during exit and widens race
        // windows with concurrent threads.
        threei::EXITING_TABLE.insert(cageid);

        cage::signal::signal::epoch_kill_all(cageid, tid as i32);
        threei::handler_table::_rm_grate_from_handler(cageid);
    }

    // Use the cage's authoritative recorded exit status so that whichever
    // thread wins the CAS (e.g. faulthandler calling _exit(1)) determines
    // the OS-level exit code.  Late threads calling exit_group(0) after
    // the cage has already been marked Exited(1) will use code=1.
    let canonical_status_arg = cage::get_cage(cageid)
        .and_then(|c| *c.final_exit_status.read())
        .map(|st| match st {
            cage::ExitStatus::Exited(code) => code as u64,
            cage::ExitStatus::Signaled(_, _) => 1u64,
        })
        .unwrap_or(status_arg as u64);

    // Call wasmtime to trigger asyncify unwind.
    // The runtime retires the thread with Core's ThreadExited (finalizes if last).
    threei::make_syscall(
        RAWPOSIX_CAGEID,
        60, // reuse exit trampoline in wasmtime
        UNUSED_NAME,
        WASMTIME_CAGEID,
        canonical_status_arg,
        cageid,
        tid,
        UNUSED_ARG, // is_last_thread: determined dynamically in OnCalledAction
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    )
}

#[cfg(test)]
mod interruptible_wait_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    use sysdefs::constants::lind_platform_const::{UNUSED_ARG, UNUSED_ID};

    fn wait(parent: u64, child: i32, options: i32) -> i64 {
        waitpid_syscall(
            parent,
            child as u32 as u64,
            parent,
            0,
            parent,
            options as u64,
            parent,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
            UNUSED_ARG,
            UNUSED_ID,
        )
    }

    #[test]
    fn pending_native_signal_interrupts_both_wait_modes() {
        sysdefs::constants::err_const::VERBOSE.get_or_init(|| 0);
        let parent = cage::alloc_cage_id().unwrap();
        let child = cage::alloc_cage_id().unwrap();
        cage::add_cage(parent, cage::Cage::new(parent, parent, "/".into(), 0));
        cage::add_cage(child, cage::Cage::new(child, parent, "/".into(), 0));
        let parent_cage = cage::get_cage(parent).unwrap();
        parent_cage.child_num.store(1, Ordering::Release);
        cage::lind_signal_init_native(parent, Arc::new(AtomicU64::new(0)), 1, true, false);

        for target in [-1, child as i32] {
            let (started_tx, started_rx) = mpsc::channel();
            let (result_tx, result_rx) = mpsc::channel();
            let waiter = std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                result_tx.send(wait(parent, target, 0)).unwrap();
            });
            started_rx.recv().unwrap();
            parent_cage.pending_signals.write().push(libc::SIGUSR1);
            assert!(cage::signal_epoch_refresh_thread(parent, 1));
            assert_eq!(
                result_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                -(libc::EINTR as i64)
            );
            waiter.join().unwrap();
            assert_eq!(wait(parent, target, libc::WNOHANG), 0);
            parent_cage.pending_signals.write().clear();
            cage::signal_epoch_reset_if_no_pending(parent);
        }

        parent_cage.pending_signals.write().push(libc::SIGUSR1);
        assert!(cage::signal_epoch_refresh_thread(parent, 1));
        let mut mask = convert_signal_mask(libc::SIGUSR1);
        assert_eq!(
            sigprocmask_syscall(
                parent,
                SIG_BLOCK as u64,
                parent,
                &mut mask as *mut u64 as u64,
                parent,
                0,
                parent,
                UNUSED_ARG,
                UNUSED_ID,
                UNUSED_ARG,
                UNUSED_ID,
                UNUSED_ARG,
                UNUSED_ID,
            ),
            0
        );
        assert!(!signal_check_trigger(parent));

        cage::remove_cage(child);
        cage::remove_cage(parent);
    }

    #[test]
    fn pending_native_signal_interrupts_pause() {
        sysdefs::constants::err_const::VERBOSE.get_or_init(|| 0);
        let cageid = cage::alloc_cage_id().unwrap();
        cage::add_cage(cageid, cage::Cage::new(cageid, cageid, "/".into(), 0));
        let cage = cage::get_cage(cageid).unwrap();
        cage::lind_signal_init_native(cageid, Arc::new(AtomicU64::new(0)), 1, true, false);
        cage.pending_signals.write().push(libc::SIGUSR1);
        assert!(cage::signal_epoch_refresh_thread(cageid, 1));

        assert_eq!(
            pause_syscall(
                cageid, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID,
                UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID,
            ),
            -(libc::EINTR as i64)
        );

        cage::remove_cage(cageid);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn pause_sleeps_until_native_signal_arrives() {
        sysdefs::constants::err_const::VERBOSE.get_or_init(|| 0);
        let cageid = cage::alloc_cage_id().unwrap();
        cage::add_cage(cageid, cage::Cage::new(cageid, cageid, "/".into(), 0));
        let cage = cage::get_cage(cageid).unwrap();
        cage::lind_signal_init_native(cageid, Arc::new(AtomicU64::new(0)), 1, true, false);
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            started_tx.send(unsafe { libc::syscall(libc::SYS_gettid) }).unwrap();
            result_tx.send(pause_syscall(
                cageid, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID,
                UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID,
            )).unwrap();
        });
        let tid = started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let slept = loop {
            let wchan = std::fs::read_to_string(format!("/proc/self/task/{tid}/wchan"))
                .unwrap_or_default();
            if wchan.contains("futex") {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let still_waiting = matches!(result_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        cage.pending_signals.write().push(libc::SIGUSR1);
        assert!(cage::signal_epoch_refresh_thread(cageid, 1));
        let result = result_rx.recv_timeout(Duration::from_secs(5));
        if result.is_ok() {
            waiter.join().unwrap();
        }
        cage::remove_cage(cageid);
        assert!(slept, "pause must sleep in a futex rather than spin");
        assert!(still_waiting, "pause returned before a signal arrived");
        assert_eq!(result.unwrap(), -(libc::EINTR as i64));
    }

    #[test]
    fn pause_rejects_missing_cage() {
        sysdefs::constants::err_const::VERBOSE.get_or_init(|| 0);
        let cageid = cage::alloc_cage_id().unwrap();
        assert_eq!(
            pause_syscall(
                cageid, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID,
                UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID,
            ),
            -(libc::ESRCH as i64)
        );
    }
}

/// Reference to Linux: https://man7.org/linux/man-pages/man3/waitpid.3p.html
///
/// waitpid() will return the cageid of waited cage, or 0 when WNOHANG is set and there is no cage already exited
/// waitpid_syscall utilizes the zombie list stored in cage struct. When a cage exited, a zombie entry will be inserted
/// into the end of its parent's zombie list. Then when parent wants to wait for any of child, it could just check its
/// zombie list and retrieve the first entry from it (first in, first out).
///
/// Blocking: when there is nothing to reap yet and WNOHANG is not set, the calling thread sleeps on
/// `cage.wait_cond` (a condition variable paired with the `cage.zombies` mutex). It is woken up by
///   - `cage_finalize` when a child exits and its zombie entry is pushed,
///   - `signal_epoch_trigger` when a signal is delivered to this cage, in which case EINTR is returned, or
///   - `epoch_kill_all` when the cage is being killed, which is also observed through `signal_check_trigger`.
/// Every condition is re-checked while holding the `zombies` mutex, so no wake-up can be lost.
pub extern "C" fn waitpid_syscall(
    cageid: u64,
    child_cageid_arg: u64,
    child_cageid_arg_cageid: u64,
    status_arg: u64,
    status_cageid: u64,
    options_arg: u64,
    options_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let status = {
        if status_arg == 0 {
            None
        } else {
            Some(sc_convert_sysarg_to_i32_ref(
                status_arg,
                status_cageid,
                cageid,
            ))
        }
    };
    let options = sc_convert_sysarg_to_i32(options_arg, options_cageid, cageid);
    let cage_id_to_wait =
        sc_convert_sysarg_to_i32(child_cageid_arg, child_cageid_arg_cageid, cageid);
    // would check when `secure` flag has been set during compilation,
    // no-op by default
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "waitpid_syscall"
        );
    }

    let nohang = options & WNOHANG != 0;

    // get the cage instance
    let cage = get_cage(cageid).unwrap();

    // The zombies mutex is held for the whole call except while sleeping in
    // `wait_cond.wait()`, which releases and re-acquires it atomically.
    let mut zombies = cage.zombies.lock();

    // if there is no pending zombies to wait, and there is no active child, return ECHILD
    if zombies.is_empty() && cage.child_num.load(SeqCst) == 0 {
        return syscall_error(
            Errno::ECHILD,
            "waitpid",
            "no existing unwaited-for child processes",
        ) as i64;
    }

    // cageid <= 0 means wait for ANY child
    // cageid < 0 actually refers to wait for any child process whose process group ID equals -pid
    // but we do not have the concept of process group in lind, so let's just treat it as cageid == 0
    let zombie = if cage_id_to_wait <= 0 {
        loop {
            if !zombies.is_empty() {
                // there are zombies available, retrieve the first one (FIFO)
                break zombies.remove(0);
            }
            if nohang {
                // no pending zombies and WNOHANG is set: return immediately
                return 0;
            }
            // A pending signal (or a kill of this cage) takes priority over sleeping again,
            // but only if there is really nothing to reap, which we just verified above.
            //
            // LIMITATION: signal_check_trigger only inspects the epoch of the cage's MAIN
            // thread, because rawposix syscalls do not receive the calling thread id. If
            // waitpid is called from a non-main thread, this check cannot see an
            // exit_group initiated by the main thread (epoch_kill_all leaves the caller's
            // own epoch untouched), so this waiter would keep sleeping and
            // wait_all_threads_exited would never finish. Calling wait()/waitpid() from a
            // non-main thread is not supported in Lind today. The fix is to check the
            // calling thread's own epoch (thread_check_killed) once the thread id is
            // available here. Tracked in the "waitpid from non-main thread" issue.
            if signal_check_trigger(cage.cageid) {
                return syscall_error(Errno::EINTR, "waitpid", "interrupted by signal") as i64;
            }
            // Another thread of this cage may have reaped the last child while we slept.
            if cage.child_num.load(SeqCst) == 0 {
                return syscall_error(
                    Errno::ECHILD,
                    "waitpid",
                    "no existing unwaited-for child processes",
                ) as i64;
            }
            // Nothing to reap yet: sleep until a child exits, a signal arrives, or the cage
            // is killed. The mutex is released while sleeping and re-acquired on wake-up.
            cage.wait_cond.wait(&mut zombies);
        }
    }
    // if cageid is specified, then we need to look up the zombie list for the id
    else {
        let target = cage_id_to_wait as u64;
        loop {
            // first let's check if the cageid is in the zombie list
            if let Some(index) = zombies.iter().position(|zombie| zombie.cageid == target) {
                // find the cage in zombie list, remove it from the list and break
                break zombies.remove(index);
            }

            // if the cageid is not in the zombie list, then we know either
            // 1. the child is still running, or
            // 2. the cage has exited, but it is not the child of this cage, or
            // 3. the cage does not exist (or its zombie was already reaped)
            // we need to make sure the child is still running, and it is the child of this cage
            match get_cage(target) {
                Some(child_cage) => {
                    // make sure the child's parent is correct
                    if child_cage.parent != cage.cageid {
                        return syscall_error(
                            Errno::ECHILD,
                            "waitpid",
                            "waited cage is not the child of the cage",
                        ) as i64;
                    }
                }
                None => {
                    // cage does not exist
                    return syscall_error(Errno::ECHILD, "waitpid", "cage does not exist") as i64;
                }
            }

            // now we have verified that the cage exists and is the child of the cage,
            // but it has not exited yet
            if nohang {
                return 0;
            }
            // Same main-thread-only limitation as in the wait-for-any branch above.
            if signal_check_trigger(cage.cageid) {
                return syscall_error(Errno::EINTR, "waitpid", "interrupted by signal") as i64;
            }
            // Sleep until a child exits, a signal arrives, or the cage is killed.
            cage.wait_cond.wait(&mut zombies);
        }
    };
    drop(zombies);

    // reach here means we already found the desired exited child
    // update the status
    if let Some(status) = status {
        *status = encode_wait_status(zombie.exit_code);
    }

    // return child's cageid
    (zombie.cageid as i64)
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getpid.2.html
///
/// Implements `getpid`.  
/// In our model, a Cage’s `pid` is simply its `cageid`, stored locally in the Cage
/// structure rather than managed by the host kernel. This allows each Cage to
/// behave like a process with its own identifier while remaining within the
/// user-space runtime.
///
/// ## Returns
/// Get the parent cage ID
pub extern "C" fn getpid_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    // would check when `secure` flag has been set during compilation,
    // no-op by default
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getpid_syscall"
        );
    }

    let cage = get_cage(cageid).unwrap();

    return (cage.cageid as i64);
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getpgid.2.html
///
/// Returns the process group ID of the process specified by pid.
/// If pid is 0, returns the process group ID of the calling process.
///
/// Lind does not implement process groups. The default RawPOSIX behavior
/// always returns the cage's own cageid. A grate can interpose on this
/// syscall to provide different process group semantics.
///
/// ## Returns
///     - The cageid (as process group ID) on success.
pub extern "C" fn getpgid_syscall(
    cageid: u64,
    pid_arg: u64,
    pid_cageid: u64,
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
            "getpgid_syscall"
        );
    }

    // Lind doesn't implement process groups. Return own cageid regardless
    // of the pid argument (matching the behavior of getpid).
    let cage = get_cage(cageid).unwrap();
    (cage.cageid as i64)
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/gettid.2.html
///
/// Implements `gettid`, returning the calling thread's lind-assigned thread
/// ID (the same value written to `child_tid`/`parent_tid` by `clone`).
/// Found by reverse-looking up the calling OS thread ID in the cage's
/// `os_tid_map`, which every runtime populates via `lind_signal_init`.
///
/// ## Returns
/// The calling thread's lind-assigned thread ID.
pub extern "C" fn gettid_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "gettid_syscall"
        );
    }

    let cage = get_cage(cageid).unwrap();
    let os_tid = unsafe { libc::syscall(libc::SYS_gettid) };
    let mut lind_tid = None;
    for entry in cage.os_tid_map.iter() {
        if *entry.value() == os_tid {
            lind_tid = Some(*entry.key() as i64);
            break;
        }
    }
    lind_tid.expect("gettid_syscall: current OS thread not registered in os_tid_map")
}

/// Reference to Linux: https://man7.org/linux/man-pages/man3/getppid.3p.html
///
/// See comments of `getpid_syscall` for more details
///
/// ## Returns
/// Get the parent cage ID
pub extern "C" fn getppid_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    // would check when `secure` flag has been set during compilation,
    // no-op by default
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        return (syscall_error(Errno::EFAULT, "getppid", "invalid Cage ID")) as i64;
    }

    let cage = get_cage(cageid).unwrap();

    return (cage.parent as i64);
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getgid.2.html
///
/// Get the real **host** group ID of the calling process.
///
/// ## Returns
/// These functions are always successful and never modify errno.
pub extern "C" fn getgid_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    // Validate that unused arguments are indeed unused.
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getgid_syscall"
        );
    }

    (unsafe { libc::getgid() } as i64)
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getgroups.2.html
///
/// Cages have no supplementary groups, so this reports an empty list and never
/// touches `list_arg`. POSIX leaves it unspecified whether the effective group
/// ID is included, and callers such as `id` add it themselves.
///
/// ## Returns
/// - 0 (number of supplementary groups) on success.
/// - `-EINVAL` if `size` is negative.
pub extern "C" fn getgroups_syscall(
    cageid: u64,
    size_arg: u64,
    size_cageid: u64,
    _list_arg: u64,
    _list_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let size = sc_convert_sysarg_to_i32(size_arg, size_cageid, cageid);
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getgroups_syscall"
        );
    }

    if size < 0 {
        return syscall_error(Errno::EINVAL, "getgroups", "negative size") as i64;
    }
    0
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getegid.2.html
///
/// Get the effective **host** group ID of the calling process.
///
/// ## Returns
/// These functions are always successful and never modify errno.
pub extern "C" fn getegid_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    // Validate that all extra arguments are unused.
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getegid_syscall"
        );
    }

    (unsafe { libc::getegid() } as i64)
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/getuid.2.html
///
/// Get the real **host** user ID of the calling process.
///
/// ## Returns
/// These functions are always successful and never modify errno.
pub extern "C" fn getuid_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    // Validate unused arguments.
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "getuid_syscall"
        );
    }

    (unsafe { libc::getuid() } as i64)
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/geteuid.2.html
///
/// Get the real **host** effective ID of the calling process.
///
/// ## Returns
/// These functions are always successful and never modify errno.
pub extern "C" fn geteuid_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    // Validate that each extra argument is unused.
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "geteuid_syscall"
        );
    }

    (unsafe { libc::geteuid() } as i64)
}

fn read_signal_action(abi: AbiDescriptor, cage_id: u64, address: u64) -> Result<SignalAction, Errno> {
    let mut bytes = [0u8; 32];
    let size = match abi {
        AbiDescriptor::Wasm32 => 24,
        AbiDescriptor::LinuxX86_64 => 32,
    };
    cage::memory::copy_from_cage(cage_id, address, &mut bytes[..size])?;
    let word = |offset| u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap());
    Ok(match abi {
        AbiDescriptor::Wasm32 => SignalAction {
            sa_handler: word(0),
            sa_mask: word(8),
            sa_flags: i32::from_ne_bytes(bytes[16..20].try_into().unwrap()),
            sa_restorer: 0,
        },
        AbiDescriptor::LinuxX86_64 => SignalAction {
            sa_handler: word(0),
            sa_flags: word(8) as i32,
            sa_restorer: word(16),
            sa_mask: word(24),
        },
    })
}

fn write_signal_action(
    abi: AbiDescriptor,
    cage_id: u64,
    address: u64,
    action: SignalAction,
) -> Result<(), Errno> {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&action.sa_handler.to_ne_bytes());
    let size = match abi {
        AbiDescriptor::Wasm32 => {
            bytes[8..16].copy_from_slice(&action.sa_mask.to_ne_bytes());
            bytes[16..20].copy_from_slice(&action.sa_flags.to_ne_bytes());
            24
        }
        AbiDescriptor::LinuxX86_64 => {
            bytes[8..16].copy_from_slice(&(action.sa_flags as u32 as u64).to_ne_bytes());
            bytes[16..24].copy_from_slice(&action.sa_restorer.to_ne_bytes());
            bytes[24..32].copy_from_slice(&action.sa_mask.to_ne_bytes());
            32
        }
    };
    cage::memory::copy_to_cage(cage_id, address, &bytes[..size])
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/sigaction.2.html
///
/// Copy the existing signal handler state from the cage into the caller-provided memory
/// (oact). Install the new handler provided by the caller into the cage’s signal handler
/// table (act). Reserved arguments must remain unused, and SIGKILL/SIGSTOP cannot be
/// modified.
///
/// # Arguments
/// * `cageid` - The ID of the cage invoking the syscall.
/// * `sig_arg` - Signal number (as u64, later cast to i32).
/// * `sig_arg_cageid` - Cage ID that owns the `sig_arg` (for validation).
/// * `act_arg` - Pointer to the new `sigaction` struct, or 0 if none.
/// * `act_arg_cageid` - Cage ID of the memory holding `act_arg`.
/// * `oact_arg` - Pointer to store the old `sigaction` struct, or 0 if not needed.
/// * `oact_arg_cageid` - Cage ID of the memory holding `oact_arg`.
///
/// # Returns
/// * `0` on success.
/// * Negative errno wrapped via `syscall_error` on failure.
pub extern "C" fn sigaction_syscall(
    cageid: u64,
    sig_arg: u64,
    sig_arg_cageid: u64,
    act_arg: u64,
    act_arg_cageid: u64,
    oact_arg: u64,
    oact_arg_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let sig = sc_convert_sysarg_to_i32(sig_arg, sig_arg_cageid, cageid);
    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "sigaction_syscall"
        );
    }

    // Retrieve the cage.
    let cage = match get_cage(cageid) {
        Some(c) => c,
        None => return (syscall_error(Errno::ECHILD, "sigaction", "Cage not found")) as i64,
    };

    let Some(runtime) = cage::cage_runtime(cageid) else {
        return syscall_error(Errno::ENODEV, "sigaction", "Cage runtime not registered") as i64;
    };
    let abi = match runtime.get_cage_abi(cageid) {
        Ok(abi) => abi,
        Err(error) => {
            eprintln!("sigaction: cannot determine cage {cageid} ABI: {error:?}");
            return syscall_error(Errno::EINVAL, "sigaction", "Unknown cage ABI") as i64;
        }
    };

    match abi {
        AbiDescriptor::LinuxX86_64 if arg4 != std::mem::size_of::<u64>() as u64 => {
            return syscall_error(Errno::EINVAL, "sigaction", "Invalid signal set size") as i64;
        }
        AbiDescriptor::Wasm32 if !sc_unusedarg(arg4, arg4_cageid) => {
            panic!("sigaction_syscall: unused argument contains unexpected value -- security violation");
        }
        _ => {}
    }

    if act_arg != 0 && (sig == SIGKILL || sig == SIGSTOP) {
        return syscall_error(Errno::EINVAL, "sigaction", "Cannot modify SIGKILL or SIGSTOP") as i64;
    }
    let action = if act_arg != 0 {
        match read_signal_action(abi, act_arg_cageid, act_arg) {
            Ok(action) => Some(action),
            Err(errno) => return syscall_error(errno, "sigaction", "Cannot read action") as i64,
        }
    } else {
        None
    };
    if oact_arg != 0 {
        let old = cage.signalhandler.get(&sig).map(|action| *action).unwrap_or_default();
        if let Err(errno) = write_signal_action(abi, oact_arg_cageid, oact_arg, old) {
            return syscall_error(errno, "sigaction", "Cannot write old action") as i64;
        }
    }
    if let Some(action) = action {
        cage.signalhandler.insert(sig, action);
    }

    0
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/kill.2.html
///
/// This function allows one cage (the caller) to send a signal to another cage
/// (the target), similar to the `kill(2)` syscall in POSIX.
///
/// ## Arguments
/// * `cageid` - The ID of the calling cage (not directly used to deliver the signal).
/// * `target_cage_arg` / `target_cage_arg_cageid` - Encoded system arguments
///   specifying the target cage ID to which the signal should be sent.
/// * `sig_arg` / `sig_arg_cageid` - Encoded system arguments specifying the signal number.
///
/// ## Returns
/// On success, returns `0`. If the target cage does not exist, returns `ESRCH`.
///
/// ## Errors
/// * `EFAULT` – Reserved arguments were not unused.
/// * `EINVAL` – Invalid target cage ID or signal number.
/// * `ESRCH` – Target cage does not exist.
pub extern "C" fn kill_syscall(
    cageid: u64,
    target_cage_arg: u64,
    target_cage_arg_cageid: u64,
    sig_arg: u64,
    sig_arg_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    // Convert target cage id and signal value.
    let target_cage = sc_convert_sysarg_to_i32(target_cage_arg, target_cage_arg_cageid, cageid);
    let sig = sc_convert_sysarg_to_i32(sig_arg, sig_arg_cageid, cageid);

    // Validate the unused arguments.
    if !(sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "kill_syscall"
        );
    }

    // Validate the target cage id: it must not be negative and typically within a system-defined maximum.
    if target_cage < 0 {
        return (syscall_error(Errno::EINVAL, "kill", "Invalid target cage id")) as i64;
    }

    // Validate the signal number: for example, it should typically be in the range 1..32.
    if sig <= 0 || sig >= 32 {
        return (syscall_error(Errno::EINVAL, "kill", "Invalid signal number")) as i64;
    }

    // If pid equals 0, then sig is sent to every process in the process
    // group of the calling process.
    // As we do not have the concept of process group, we just send the signal
    // to itself
    let target_cage = {
        if target_cage == 0 {
            cageid
        } else {
            target_cage as u64
        }
    };

    // Optionally, you could verify that certain signals (e.g., SIGKILL, SIGSTOP)
    // are handled with special semantics; however, in this implementation we assume they are valid.

    // Attempt to send the signal using a helper function such as lind_send_signal.
    // This helper returns a boolean indicating whether the operation was successful.
    // The caller's cage id is not directly used to send the signal; instead, the target cage id is used.
    if !lind_send_signal(target_cage as u64, sig) {
        return (syscall_error(Errno::ESRCH, "kill", "Target cage does not exist")) as i64;
    }

    0
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/sigprocmask.2.html
///
/// This function allows a cage to examine or change its
/// signal mask, i.e., the set of signals currently blocked from delivery.
/// If `oldset` is provided, copies the current signal mask into it. If `set` is
/// provided, updates the mask according to `how`:
///    - `SIG_BLOCK`: add signals from `set` to the mask.
///    - `SIG_UNBLOCK`: remove signals from `set` from the mask; if any pending
///       signals are now unblocked, trigger a signal epoch.
///    - `SIG_SETMASK`: replace the mask with `set`; if any previously blocked
///       pending signals are now unblocked, trigger a signal epoch.
///
/// ## Arguments
/// * `cageid` – The ID of the calling cage.
/// * `how_arg` / `how_cageid` – Encoded argument specifying how the mask is modified
///   (`SIG_BLOCK`, `SIG_UNBLOCK`, or `SIG_SETMASK`).
/// * `set_arg` / `set_cageid` – Optional pointer to a new signal set.
///   - If provided, defines the signals to block, unblock, or set.
///   - If null, the mask is not modified.
/// * `oldset_arg` / `oldset_cageid` – Optional pointer where the previous mask
///   should be stored.
///
/// ## Returns:
/// Returns `0` on success, or an error code (`EINVAL`, `EFAULT`) on failure.
///
/// ## Errors
/// * `EFAULT` – Reserved arguments were not unused.
/// * `EINVAL` – Invalid value passed for `how`.
pub extern "C" fn sigprocmask_syscall(
    cageid: u64,
    how_arg: u64,
    how_cageid: u64,
    set_arg: u64,
    set_cageid: u64,
    oldset_arg: u64,
    oldset_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let how = sc_convert_sysarg_to_i32(how_arg, how_cageid, cageid);
    let set = sc_convert_sigset(set_arg, set_cageid, cageid);
    let oldset = sc_convert_sigset(oldset_arg, oldset_cageid, cageid);
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "sigprocmask_syscall"
        );
    }

    let cage = get_cage(cageid).unwrap();

    let mut res = 0;

    if let Some(some_oldset) = oldset {
        *some_oldset = cage.sigset.load(Relaxed);
    }

    if let Some(some_set) = set {
        let curr_sigset = cage.sigset.load(Relaxed);
        res = match how {
            SIG_BLOCK => {
                // Block signals in set
                cage.sigset.store(curr_sigset | *some_set, Relaxed);
                0
            }
            SIG_UNBLOCK => {
                cage.sigset.store(curr_sigset & !*some_set, Relaxed);
                0
            }
            SIG_SETMASK => {
                cage.sigset.store(*some_set, Relaxed);
                0
            }
            _ => syscall_error(Errno::EINVAL, "sigprocmask", "Invalid value for how"),
        };
        if res == 0 {
            cage::signal_epoch_reset_if_no_pending(cageid);
            if !cage::lind_check_no_pending_signal(cageid) {
                cage::lind_notify_signal(cageid);
            }
        }
    }
    (res) as i64
}

/// The fixed (soft == hard) limit Lind reports for `resource`, if supported.
fn fixed_rlimit(resource: u32) -> Option<u64> {
    match resource {
        RLIMIT_STACK => Some(8 * 1024 * 1024),
        RLIMIT_NOFILE => Some(1024),
        RLIMIT_DATA | RLIMIT_RSS | RLIMIT_AS => Some(MAX_LINEAR_MEMORY_SIZE),
        RLIMIT_NPROC => Some(MAX_CAGEID as u64),
        RLIMIT_CORE => Some(0),
        _ => None,
    }
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/prlimit.2.html
///
/// Reads or sets resource limits.
/// Each resource has an associated soft and hard limit defined by rlimit struct.
/// soft limit is the value that kernel enforces for the reponse. Hard limit the ceiling for how high the soft limit can be set.
/// An unprevileged process may set only the soft limit and irreversibly lower hard limit.
/// A previleged process may make arbitrary changes to either hard/soft values.
/// Returned limits use 32-bit fields for Wasm cages and 64-bit fields for native MPK cages.
/// ## Returns
/// On success, returns 0. On error, -1 is returned, and errno is set.

pub extern "C" fn prlimit64_syscall(
    cageid: u64,
    arg1: u64, //arg1: pid (0 = current process)
    arg1_cageid: u64,
    arg2: u64, //arg2: which resource( RLIMIT_NOFILE, etc)
    arg2_cageid: u64,
    arg3: u64, //arg3: pointer to new limit (Null for getrlimit)
    arg3_cageid: u64,
    arg4: u64, //arg4: pointer to receive current limit (NULL for setrlimit)
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    //pid has to be zero
    let pid = sc_convert_sysarg_to_i32(arg1, arg1_cageid, cageid);
    if pid != 0 {
        lind_debug_panic!("prlimit64: unsupported pid {}", pid);
        return (syscall_error(Errno::ESRCH, "prlimit64", "Only supports pid = 0")) as i64;
    }

    if !(sc_unusedarg(arg5, arg5_cageid) && sc_unusedarg(arg6, arg6_cageid)) {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "prlimit64_syscall",
        );
    }
    // get resource numeber from arg2
    let resource = sc_convert_sysarg_to_u32(arg2, arg2_cageid, cageid);

    // Limits are fixed (soft == hard), so setrlimit can only succeed when it
    // leaves them unchanged, e.g. GNU make's `rlim_cur = rlim_max`.
    if !sc_convert_arg_nullity(arg3, arg3_cageid, cageid) {
        let new_limit = match convert_rlimit_from_user(cageid, arg3, arg3_cageid) {
            Ok(limit) => limit,
            Err(e) => {
                return (syscall_error(e, "prlimit64", "could not read resource limit")) as i64
            }
        };
        let unchanged = fixed_rlimit(resource)
            .is_some_and(|v| new_limit.rlim_cur == v && new_limit.rlim_max == v);
        if !unchanged {
            lind_debug_panic!("prlimit64: setrlimit not supported");
            return (syscall_error(Errno::EPERM, "prlimit64", "setrlimit not supported")) as i64;
        }
    }

    // handle getrlimit calls
    if !sc_convert_arg_nullity(arg4, arg4_cageid, cageid) {
        let limit = fixed_rlimit(resource).unwrap_or_else(|| {
            lind_debug_panic!("prlimit64: unsupported resource {}", resource);
            0
        });
        let old_limit = Rlimit64 {
            rlim_cur: limit,
            rlim_max: limit,
        };
        if let Err(e) = convert_rlimit_to_user(cageid, arg4, arg4_cageid, old_limit) {
            return (syscall_error(e, "prlimit64", "could not write resource limit")) as i64;
        }
    }

    0 //success
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/sched_yield.2.html
///
/// Causes the calling thread to relinquish the CPU. The thread is moved to the end
/// of the queue for its static priority and a new thread gets to run.
///
/// ## Returns
/// On success, returns 0. On error, -1 is returned, and errno is set.
pub extern "C" fn sched_yield_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    // Validate that each extra argument is unused.
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "sched_yield_syscall"
        );
    }

    (unsafe { sched_yield() }) as i64
}

/// Dummy `rseq` implementation.
///
/// RawPOSIX does not currently model restartable sequences. Report ENOSYS so
/// libc falls back to its no-rseq path, matching a kernel built without rseq support.
pub extern "C" fn rseq_syscall(
    _cageid: u64,
    _rseq: u64,
    _rseq_cageid: u64,
    _rseq_len: u64,
    _rseq_len_cageid: u64,
    _flags: u64,
    _flags_cageid: u64,
    _sig: u64,
    _sig_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i64 {
    //enosys handling for rseq does not seem to be active in the glibc version used for mpk
    // syscall_error(Errno::ENOSYS, "rseq", "restartable sequences not supported") as i64
    0 as i64
}

/// Dummy `set_robust_list` implementation.
///
/// RawPOSIX does not currently model the robust futex list. Report ENOSYS so
/// libc falls back to its no-robust-list path, matching a kernel built without support.
pub extern "C" fn set_robust_list_syscall(
    _cageid: u64,
    _head: u64,
    _head_cageid: u64,
    _len: u64,
    _len_cageid: u64,
    _arg3: u64,
    _arg3_cageid: u64,
    _arg4: u64,
    _arg4_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i64 {
    // syscall_error(Errno::ENOSYS, "set_robust_list", "robust futex list not supported") as i64
    0 as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/rt_sigsuspend.2.html
///
/// Atomically saves the current signal mask into `oldset`, replaces it with
/// `set`, and suspends the cage until a signal arrives.  Always returns -1
/// with errno EINTR.
///
/// Saving the old mask here (rather than in a separate sigprocmask call in
/// glibc) removes the last wasm round-trip before the mask swap: the entire
/// sequence — save old mask, install new mask, check pending signals, spin —
/// happens inside a single host call with no epoch injection points in between.
pub extern "C" fn sigsuspend_syscall(
    cageid: u64,
    set_arg: u64,
    set_cageid: u64,
    oldset_arg: u64,
    oldset_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let set = sc_convert_sigset(set_arg, set_cageid, cageid);
    if !(sc_unusedarg(arg3, arg3_cageid)
    && sc_unusedarg(arg4, arg4_cageid)
    && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
        {
            panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "sigsuspend_syscall"
        );
    }
    
    let cage = get_cage(cageid).unwrap();
    let curr_sigset = cage.sigset.load(Relaxed);
    
    if !sc_unusedarg(oldset_arg, oldset_cageid) {
        let oldset = sc_convert_sigset(oldset_arg, oldset_cageid, cageid);
        if let Some(some_oldset) = oldset {
            *some_oldset = curr_sigset;
        }
    }

    if let Some(some_set) = set {
        // Signals that transition from blocked to unblocked
        let unblocked_signals = (curr_sigset ^ *some_set) & curr_sigset;
        let has_unblocked_pending = cage
            .pending_signals
            .read()
            .iter()
            .any(|signo| (unblocked_signals & convert_signal_mask(*signo)) != 0);
        // Store the mask before notifying: the runtime checks deliverability
        // against the current mask
        cage.sigset.store(*some_set, Relaxed);
        if has_unblocked_pending {
            cage::lind_notify_signal(cage.cageid);
        }
    }

    loop {
        if signal_check_trigger(cageid) {
            return (syscall_error(Errno::EINTR, "sigsuspend", "interrupted by signal")) as i64;
        }
        unsafe { sched_yield() };
    }
}

/// Wait until a deliverable signal interrupts the cage's main thread.
///
/// Like waitpid, this is main-thread-only: RawPOSIX does not receive a calling
/// thread ID, and signal_check_trigger inspects only the main thread's epoch.
pub extern "C" fn pause_syscall(
    cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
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
    if !(sc_unusedarg(arg1, arg1_cageid)
        && sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!("pause_syscall: unused arguments contain unexpected values -- security violation");
    }

    let Some(cage) = get_cage(cageid) else {
        return syscall_error(Errno::ESRCH, "pause", "cage does not exist") as i64;
    };
    // Signal notifiers take this same mutex before notifying, preventing a
    // wakeup from being lost between the epoch check and sleeping.
    let mut zombies = cage.zombies.lock();
    loop {
        if signal_check_trigger(cageid) {
            return syscall_error(Errno::EINTR, "pause", "interrupted by signal") as i64;
        }
        cage.wait_cond.wait(&mut zombies);
    }
}

/// Reference to Linux: https://man7.org/linux/man-pages/man2/alarm.2.html
///
/// Rudimentary `alarm` implementation:
/// - Stores one pending alarm per cage.
/// - Uses host `clock_nanosleep` for timing in a helper thread.
/// - Delivers expiration by calling `lind_send_signal(cageid, SIGALRM)`.
///
/// ## Returns
/// Number of seconds remaining for any previously scheduled alarm.
pub extern "C" fn alarm_syscall(
    cageid: u64,
    seconds_arg: u64,
    seconds_cageid: u64,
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
    let seconds = sc_convert_sysarg_to_u32(seconds_arg, seconds_cageid, cageid);

    if !(sc_unusedarg(arg2, arg2_cageid)
        && sc_unusedarg(arg3, arg3_cageid)
        && sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "alarm_syscall"
        );
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let state = alarm_state_table()
        .entry(cageid)
        .or_insert_with(|| {
            Arc::new(AlarmState {
                generation: AtomicU64::new(0),
                deadline_unix_s: AtomicU64::new(0),
            })
        })
        .clone();

    let prev_deadline = state.deadline_unix_s.load(Acquire);
    let prev_remaining = prev_deadline.saturating_sub(now_secs);

    // Bump generation first so older timer threads are canceled.
    let generation = state.generation.fetch_add(1, SeqCst) + 1;

    if seconds == 0 {
        state.deadline_unix_s.store(0, Release);
        return prev_remaining as i64;
    }

    let deadline = now_secs.saturating_add(seconds as u64);
    state.deadline_unix_s.store(deadline, Release);

    let state_for_thread = state.clone();
    std::thread::spawn(move || {
        let req = libc::timespec {
            tv_sec: seconds as libc::time_t,
            tv_nsec: 0,
        };

        unsafe {
            libc::syscall(
                libc::SYS_clock_nanosleep,
                libc::CLOCK_MONOTONIC,
                0,
                &req as *const libc::timespec,
                std::ptr::null_mut::<libc::timespec>(),
            );
        }

        if state_for_thread.generation.load(SeqCst) == generation
            && state_for_thread.deadline_unix_s.load(Acquire) == deadline
        {
            state_for_thread.deadline_unix_s.store(0, Release);
            let _ = lind_send_signal(cageid, SIGALRM);
        }
    });

    prev_remaining as i64
}

/// Reference to Linux: https://man7.org/linux/man-pages/man3/setitimer.3p.html
///
/// This syscall allows a cage to set or retrieve the value of an interval timer.
/// Currently only `ITIMER_REAL` is supported, which decrements in real (wall-clock)
/// time and delivers `SIGALRM` upon expiration.
///
/// For `ITIMER_REAL`:  
///    - If `old_value` is provided, copies the current timer’s remaining time and interval
///      into it.  
///    - If `new_value` is provided, updates the interval timer with the new durations.  
/// For `ITIMER_VIRTUAL` and `ITIMER_PROF`, no action is taken (not implemented).
///
/// ## Arguments
/// * `cageid` – The ID of the calling cage.
/// * `which_arg` / `which_arg_cageid` – Encoded argument specifying which timer to use
///   (`ITIMER_REAL`, `ITIMER_VIRTUAL`, `ITIMER_PROF`). Only `ITIMER_REAL` is implemented.
/// * `new_value_arg` / `new_value_arg_cageid` – Pointer to a new `itimerval` struct.
///   If non-null, this specifies the new timer settings.
/// * `old_value_arg` / `old_value_arg_cageid` – Pointer to an `itimerval` struct
///   where the previous timer value should be stored. If non-null, the current
///   timer is copied here before being changed.
///
/// ## Returns
/// * `0` on success.
/// * Negative errno (`EFAULT`, etc.) on failure.
pub extern "C" fn setitimer_syscall(
    cageid: u64,
    which_arg: u64,
    which_arg_cageid: u64,
    new_value_arg: u64,
    new_value_arg_cageid: u64,
    old_value_arg: u64,
    old_value_arg_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let which = sc_convert_sysarg_to_i32(which_arg, which_arg_cageid, cageid);
    let new_value = sc_convert_itimerval(new_value_arg, new_value_arg_cageid, cageid);
    let old_value = sc_convert_itimerval_mut(old_value_arg, old_value_arg_cageid, cageid);
    // Validate that extra arguments are indeed unused.
    if !(sc_unusedarg(arg4, arg4_cageid)
        && sc_unusedarg(arg5, arg5_cageid)
        && sc_unusedarg(arg6, arg6_cageid))
    {
        panic!(
            "{}: unused arguments contain unexpected values -- security violation",
            "setitimer_syscall"
        );
    }

    // get the cage instance
    let cage = get_cage(cageid).unwrap();

    match which {
        ITIMER_REAL => {
            if let Some(some_old_value) = old_value {
                let (curr_duration, next_duration) = cage.interval_timer.get_itimer();
                some_old_value.it_value.tv_sec = curr_duration.as_secs() as i64;
                some_old_value.it_value.tv_usec = curr_duration.subsec_millis() as i64;
                some_old_value.it_interval.tv_sec = next_duration.as_secs() as i64;
                some_old_value.it_interval.tv_usec = next_duration.subsec_millis() as i64;
            }

            if let Some(some_new_value) = new_value {
                let curr_duration = Duration::new(
                    some_new_value.it_value.tv_sec as u64,
                    some_new_value.it_value.tv_usec as u32,
                );
                let next_duration = Duration::new(
                    some_new_value.it_interval.tv_sec as u64,
                    some_new_value.it_interval.tv_usec as u32,
                );

                cage.interval_timer.set_itimer(curr_duration, next_duration);
            }
        }

        _ => { /* ITIMER_VIRTUAL and ITIMER_PROF is not implemented*/ }
    }
    0
}
