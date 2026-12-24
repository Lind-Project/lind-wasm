//! MPK implementation of the draft Lind-IF.
//!
//! Core drives clone (`duplicate_cage`/`duplicate_thread`), exec
//! (`init_cage`, `create_thread`, `apply_staging_cage`) and exit
//! (`terminate_thread`, `terminate_cage`) through this interface. The initial
//! cage is prepared and started through the same Lind-IF operations.

use super::execute::{
    GuestPtrArray, InitialMpkReservation, MpkLaunch, PreparedMpkExec, enter_initial_mpk,
    exec_mpk_internal, prepare_initial_mpk, prepare_mpk_exec,
};
use super::pkeys;
use super::RuntimeInfo::{InitialMpkState, MpkCage, insert_mpk_cage, mpk_cage, remove_mpk_cage};
use super::syscalls::{defer_exec_handoff, defer_thread_exit, mpk_clone, release_cage_runtime};
use crate::staging::StagingTable;
use crate::cage_table::CageTable;
use crate::{memory, signal, unsupported};
use lind_if::{
    AbiDescriptor, CageId, ConstLocalBuffer, Errno, GuestAddress, HandlerReturn, HostAddress,
    LindAbiConversion, LindArgVec, LindCloneArgs, LindError, LindHandlerCall, LindInitArgs,
    LindDuplicateMappingArgs, LindIovecAccess, LindMmapArgs, LindMprotectArgs, LindMunmapArgs, LindResult, LindRuntime,
    LindThreadDuplicateArgs, LocalBuffer, ThreadDuplicateMode, ThreadId, UserPtr, VmmapCopier,
};
use std::sync::{Arc, mpsc};
use sysdefs::constants::fs_const::MAP_RUNTIME;
use sysdefs::constants::lind_platform_const::MAX_CAGEID;
use typemap::datatype_conversion::sc_convert_ptr_to_host;
use wasmtime_lind_multi_process::THREAD_START_ID;

/// Exec images prepared by `init_cage` until `apply_staging_cage` replaces the
/// target's image with them.
static STAGED_EXECS: StagingTable<PreparedMpkExec> = StagingTable::new();
static PENDING_FORKS: CageTable<Arc<dyn VmmapCopier>> = CageTable::new();
fn remove_cage(cage_id: CageId, entry: &Arc<MpkCage>) -> LindResult<()> {
    if remove_mpk_cage(cage_id, entry) {
        Ok(())
    } else {
        eprintln!("[lind-mpk] cage {cage_id} changed during cleanup");
        Err(LindError::Other(Errno::EIO))
    }
}

fn wait_for_termination(entry: &MpkCage) {
    let mut wait = entry.lifecycle_wait.lock().unwrap();
    while matches!(
        *entry.lifecycle.read().unwrap_or_else(|error| error.into_inner()),
        InitialMpkState::Terminating
    ) {
        wait = entry.lifecycle_changed.wait(wait).unwrap();
    }
}

fn terminate_entry(cage_id: CageId, entry: &Arc<MpkCage>) -> LindResult<()> {
    let previous = {
        let mut state = entry.lifecycle.write().unwrap_or_else(|error| {
            eprintln!("[lind-mpk] cage {cage_id} lifecycle lock poisoned during teardown");
            error.into_inner()
        });
        if matches!(*state, InitialMpkState::Terminating) {
            drop(state);
            wait_for_termination(entry);
            return Ok(());
        }
        if matches!(*state, InitialMpkState::Terminated { .. }) {
            return Ok(());
        }
        std::mem::replace(&mut *state, InitialMpkState::Terminating)
    };
    // A thread holding the thread-map lock can itself look up a cage.
    let (terminated, image) = previous.into_terminated();
    release_cage_runtime(cage_id, image);
    let _wait = entry.lifecycle_wait.lock().unwrap();
    let mut state = entry.lifecycle.write().unwrap_or_else(|error| error.into_inner());
    *state = terminated;
    let result = remove_cage(cage_id, entry);
    entry.lifecycle_changed.notify_all();
    result
}

/// A guest argv/envp array. The array and its strings are guest addresses of
/// the owning cage; in a gs-forked cage they are shifted by its logical
/// offset.
fn guest_ptr_array(ptr: &UserPtr) -> GuestPtrArray {
    GuestPtrArray {
        ptr: sc_convert_ptr_to_host(ptr.address, ptr.cage_id) as *const u64,
        cageid: ptr.cage_id,
    }
}

/// The errno of an exec failure: the OS error behind it, if any.
fn exec_error(error: &anyhow::Error, default: Errno) -> LindError {
    let errno = error
        .downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::raw_os_error)
        .and_then(|errno| Errno::from_discriminant(errno).ok());
    LindError::Other(errno.unwrap_or(default))
}

#[derive(Debug, Default)]
pub struct MpkRuntime;

fn initial_strings(vector: &LindArgVec) -> LindResult<Vec<String>> {
    let LindArgVec::Host(values) = vector else {
        return Err(LindError::Other(Errno::EINVAL));
    };
    values
        .iter()
        .map(|value| {
            if value.contains(&0) {
                return Err(LindError::Other(Errno::EINVAL));
            }
            String::from_utf8(value.clone()).map_err(|_| LindError::Other(Errno::EINVAL))
        })
        .collect()
}

impl LindRuntime for MpkRuntime {
    fn init_runtime(&self, args: &lind_if::LindInitRuntimeArgs) -> LindResult<()> {
        super::execute::init_mpk(args.cage_manager.clone())?;
        super::execute::configure_initial_mpk(args.no_interpose);
        Ok(())
    }

    fn belongs_to_runtime(&self, exe_path: &str) -> LindResult<bool> {
        // Position-independent ELF images; `.lfi` images belong to LFI.
        Ok(crate::image::classify(exe_path) == crate::image::ImageKind::ElfDyn
            && !crate::image::has_lfi_extension(exe_path))
    }

    fn get_host_address(
        &self,
        _cage_id: CageId,
        _guest_address: GuestAddress,
    ) -> LindResult<HostAddress> {
        unsupported()
    }

    fn get_guest_address(
        &self,
        _cage_id: CageId,
        _host_address: HostAddress,
    ) -> LindResult<GuestAddress> {
        unsupported()
    }

    fn get_cage_abi(&self, cage_id: CageId) -> LindResult<AbiDescriptor> {
        cage::get_cage(cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        Ok(AbiDescriptor::LinuxX86_64)
    }

    fn reservation_size(&self) -> LindResult<u64> {
        Ok(super::CAGE_RESERVATION_SIZE as u64)
    }

    fn guest_address_bits(&self) -> LindResult<u8> {
        Ok(64)
    }

    fn init_cage(
        &self,
        cage_id: CageId,
        exe_path: &str,
        init_args: &LindInitArgs,
        is_staging: bool,
    ) -> LindResult<()> {
        if !is_staging {
            let args = initial_strings(&init_args.argv)?;
            if args.is_empty() {
                return Err(LindError::Other(Errno::EINVAL));
            }
            let vars = initial_strings(&init_args.envp)?
                .into_iter()
                .map(|value| {
                    let (key, value) = value
                        .split_once('=')
                        .ok_or(LindError::Other(Errno::EINVAL))?;
                    Ok((key.to_owned(), Some(value.to_owned())))
                })
                .collect::<LindResult<Vec<_>>>()?;
            let entry = mpk_cage(cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
            let mut initial = entry.lifecycle.write().unwrap();
            let reservation = match &*initial {
                InitialMpkState::Reserved(reservation) => reservation.clone(),
                InitialMpkState::Terminated { .. } => return Err(LindError::Other(Errno::ENOENT)),
                _ => return Err(LindError::Other(Errno::EBUSY)),
            };
            let mut launch = MpkLaunch {
                args,
                vars,
                no_interpose: false,
            };
            // `exe_path` selects the image; argv[0] remains guest-controlled.
            let argv0 = std::mem::replace(&mut launch.args[0], exe_path.to_owned());
            let mut image = prepare_initial_mpk(launch, cage_id, reservation).map_err(|error| {
                eprintln!("[lind-mpk] failed to prepare initial image: {error:#}");
                exec_error(&error, Errno::ENOEXEC)
            })?;
            image.set_argv0(argv0);
            *initial = InitialMpkState::Prepared(image);
            return Ok(());
        }
        let (LindArgVec::Guest(argv), LindArgVec::Guest(envp)) = (&init_args.argv, &init_args.envp)
        else {
            // Host vectors (built by Core, e.g. for the initial cage) are not
            // passed by exec.
            return unsupported();
        };
        // Copy everything out of the old image now; a failure leaves it
        // untouched and returns the errno to it.
        let image = prepare_mpk_exec(exe_path, guest_ptr_array(argv), guest_ptr_array(envp))
            .map_err(|error| {
                eprintln!("[lind-mpk] failed to stage exec image: {error:#}");
                exec_error(&error, Errno::EINVAL)
            })?;
        STAGED_EXECS.insert(cage_id, image)
    }

    fn apply_staging_cage(
        &self,
        staging_id: CageId,
        target_cage_id: CageId,
        commit: ::lind_if::ExecCommit,
    ) -> LindResult<()> {
        match threei::get_cage_runtime(target_cage_id) {
            Some(threei::threei_const::RUNTIME_TYPE_MPK) => {}
            Some(_) => return Err(LindError::Other(Errno::ENOSYS)),
            None => return Err(LindError::Other(Errno::ESRCH)),
        }
        let staged = STAGED_EXECS
            .take(staging_id)
            .ok_or(LindError::Other(Errno::EINVAL))?;
        if staged.main_thread.is_none() {
            return Err(LindError::Other(Errno::EINVAL));
        }
        // Tears down the target's namespace and memory, loads the staged
        // program and jumps into it as the initial thread on the calling OS
        // thread; it only returns on failure. The target must be an MPK cage;
        // switching runtimes on exec is not supported (see lind-boot's exec
        // shim).
        //
        // TODO: failures after the old image is torn down (loading the
        // program, setting up its stack) are past the point of no return but
        // are still returned to the destroyed image. Implementation steps:
        // 1. Load ld.so and the program into a fresh reservation before
        //    tearing down the old namespace, so these failures return here.
        // 2. Terminate the cage on any later failure instead of returning.
        match exec_mpk_internal(target_cage_id, staged.image, commit) {
            Ok(_) => Ok(()),
            Err(error) => {
                eprintln!("[lind-mpk] exec failed: {error:#}");
                Err(exec_error(&error, Errno::ENOEXEC))
            }
        }
    }

    fn release_exec_image(
        &self,
        cage_id: CageId,
        _thread_id: ThreadId,
        handoff: lind_if::ExecHandoff,
    ) -> LindResult<()> {
        // `thread_id` must be the calling thread, identified by its OS thread
        // as in `terminate_thread`.
        let entry = super::RuntimeInfo::mpk_running_cage(cage_id)
            .ok_or(LindError::Other(Errno::ESRCH))?;
        let (image, _) = entry.running().ok_or(LindError::Other(Errno::ESRCH))?;
        if image.pid != 0 {
            // A cage in a forked host process (`mpk-process-fork`) cannot be
            // taken over by a runtime in this process.
            return unsupported();
        }
        // Completes like an exit once the syscall returned to the
        // supervisor: the MPK state is released there and the handoff runs
        // in place of Core's ThreadExited.
        defer_exec_handoff(cage_id, handoff);
        Ok(())
    }

    fn duplicate_cage(&self, cage_id: CageId, new_cage_id: CageId, copier: Arc<dyn VmmapCopier>) -> LindResult<()> {
        if cage_id == new_cage_id {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let entry = mpk_cage(new_cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        if !matches!(*entry.lifecycle.read().unwrap(), InitialMpkState::Reserved(_)) {
            return Err(LindError::Other(Errno::EBUSY));
        }
        PENDING_FORKS.insert_if_absent(new_cage_id, Arc::new(copier))
            .map_err(|_| LindError::Other(Errno::EBUSY))
    }

    fn terminate_cage(&self, cage_id: CageId) -> LindResult<()> {
        PENDING_FORKS.remove(cage_id);
        // A staging cage only holds its copied arguments.
        if STAGED_EXECS.take(cage_id).is_some() {
            return Ok(());
        }
        let Some(entry) = mpk_cage(cage_id) else {
            return Ok(());
        };
        // Core calls this for the cage's last thread once it exited
        // (`LindCore::thread_exited`), so only the cage-level state
        // remains. Stopping threads that still run (exit_group's
        // epoch_kill_all) is done by RawPOSIX before they exit.
        terminate_entry(cage_id, &entry)
    }

    fn create_thread(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        args: &LindCloneArgs,
    ) -> LindResult<()> {
        // Only the initial thread of a staged exec image. It runs as
        // THREAD_START_ID on the execing OS thread, which jumps into ld.so in
        // `apply_staging_cage`; entry and stack come from the loaded program.
        if thread_id != THREAD_START_ID as ThreadId {
            return Err(LindError::Other(Errno::EINVAL));
        }
        if STAGED_EXECS.set_main_thread(cage_id, thread_id)? {
            return Ok(());
        }
        if args.flags != 0 || args.stack.is_some() || args.tls.is_some() {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let Some(entry) = mpk_cage(cage_id) else {
            return unsupported();
        };
        let mut state = entry.lifecycle.write().unwrap();
        match &*state {
            InitialMpkState::Prepared(_) => {}
            InitialMpkState::Reserved(_) => return Err(LindError::Other(Errno::EINVAL)),
            InitialMpkState::Terminated { .. } => return Err(LindError::Other(Errno::ENOENT)),
            _ => return Err(LindError::Other(Errno::EBUSY)),
        }
        let InitialMpkState::Prepared(image) =
            std::mem::replace(&mut *state, InitialMpkState::Starting)
        else {
            unreachable!()
        };
        let (ready_sender, ready_receiver) = mpsc::channel();
        let worker_entry = Arc::clone(&entry);
        if let Err(error) = std::thread::Builder::new()
            .name(format!("mpk-{cage_id}-{thread_id}"))
            .spawn(move || {
                let result = enter_initial_mpk(image, cage_id, worker_entry, &ready_sender);
                if let Err(error) = &result {
                    eprintln!("[lind-mpk] failed to enter initial image: {error:#}");
                    if ready_sender.send(Err(exec_error(error, Errno::EIO))).is_err() {
                        eprintln!("[lind-mpk] initial startup receiver disappeared");
                    }
                }
            })
        {
            state.terminate();
            remove_cage(cage_id, &entry)?;
            eprintln!("[lind-mpk] cannot spawn initial thread: {error}");
            return Err(LindError::Other(Errno::EAGAIN));
        }
        drop(state);
        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(error) => {
                eprintln!("[lind-mpk] initial thread disappeared during startup: {error}");
                terminate_entry(cage_id, &entry)?;
                Err(LindError::Other(Errno::EIO))
            }
        }
    }

    fn duplicate_thread(
        &self,
        source_cage_id: CageId,
        _source_thread_id: ThreadId,
        destination_cage_id: CageId,
        new_thread_id: ThreadId,
        args: &LindThreadDuplicateArgs,
    ) -> LindResult<()> {
        // The clone entry derives fork vs. thread from the clone flags again
        // and treats a zero child cage as a thread clone.
        let child_cageid = match args.mode {
            ThreadDuplicateMode::SyscallFork if destination_cage_id != source_cage_id => {
                destination_cage_id
            }
            ThreadDuplicateMode::PthreadClone if destination_cage_id == source_cage_id => 0,
            ThreadDuplicateMode::SyscallFork | ThreadDuplicateMode::PthreadClone => {
                return Err(LindError::Other(Errno::EINVAL));
            }
            ThreadDuplicateMode::RawInterrupted => {
                // Implementation steps:
                // 1. Require the source thread to be stopped by Core with its
                //    interrupted register state saved (signal frame), not at
                //    a syscall entry.
                // 2. Build the child as in `gs_fork`, but resume it from the
                //    saved register state on a copy of the guest stack instead
                //    of a syscall return, without injecting a return value.
                // 3. Leave the source's saved state untouched so Core can
                //    restore its prior stop state.
                return unsupported();
            }
        };
        // Deviation: `set_parent_tid`/`set_child_tid` are unused; the thread
        // path performs the CLONE_PARENT_SETTID/CLONE_CHILD_SETTID stores
        // from `clone_args` itself.
        // The parent continuation returns through the calling handlers, where
        // Core returns `parent_result`. Children resume at the guest syscall
        // entry with `child_result` and do not return here.
        let copier = if child_cageid != 0 {
            Some(PENDING_FORKS.remove(child_cageid)
                .ok_or(LindError::Other(Errno::ENOENT))?.as_ref().clone())
        } else {
            None
        };
        let ret = mpk_clone(
            args.clone_args.address,
            args.clone_args.cage_id,
            source_cage_id,
            child_cageid,
            new_thread_id,
            args.child_result,
            copier,
        );
        if ret < 0 {
            return Err(LindError::from_errno_return(ret));
        }
        match args.mode {
            // The GS-fork child already runs on its own host thread. Hold the
            // parent while Core has it registered as a CLONE_VFORK child.
            // (Not with `mpk-process-fork`: the parent cannot observe that
            // child's exec/exit in this table.)
            ThreadDuplicateMode::SyscallFork if !cfg!(feature = "mpk-process-fork") => {
                cage::vfork_wait(destination_cage_id)
            }
            _ => {}
        }
        Ok(())
    }

    fn terminate_thread(
        &self,
        cage_id: CageId,
        _thread_id: ThreadId,
        status: i32,
    ) -> LindResult<()> {
        // `thread_id` must be the calling thread, which is identified by its
        // OS thread instead. This only commits the thread to exit; it is
        // retired at its next scheduling point, once the syscall handler
        // returned through 3i (`retire_pending_exit`), so locks and guards
        // on the call path are released first.
        // Terminating another thread is not supported. Implementation steps:
        // 1. Mark the thread for termination and interrupt it through its
        //    epoch (as exit_group's epoch_kill_all does).
        // 2. The interrupted thread enters the supervisor and is retired at
        //    that scheduling point as above.
        defer_thread_exit(cage_id, status);
        Ok(())
    }

    fn notify_signal(&self, cage_id: CageId, thread_id: ThreadId) -> LindResult<()> {
        signal::notify_epoch_thread(cage_id, thread_id)
    }

    fn run_handler(&self, cage_id: CageId, call: &LindHandlerCall) -> LindResult<HandlerReturn> {
        super::trampoline::run_handler(cage_id, call)
    }

    fn do_mmap(
        &self,
        cage_id: CageId,
        args: &LindMmapArgs,
        is_reservation: bool,
    ) -> LindResult<HostAddress> {
        if is_reservation {
            memory::validate_reservation(args, self.reservation_size()?)?;
            if cage_id >= MAX_CAGEID as u64 {
                return Err(LindError::Other(Errno::EINVAL));
            }
            loop {
                let entry = Arc::new(MpkCage::new(InitialMpkState::Reserving));
                let mut state = entry.lifecycle.write().unwrap();
                if let Err(current) = insert_mpk_cage(cage_id, Arc::clone(&entry)) {
                    drop(state);
                    let current_state = current.lifecycle.read().unwrap();
                    if matches!(*current_state, InitialMpkState::Terminating) {
                        drop(current_state);
                        wait_for_termination(&current);
                        continue;
                    }
                    if matches!(*current_state, InitialMpkState::Terminated { .. }) {
                        continue;
                    }
                    return Err(LindError::Other(Errno::EBUSY));
                }
                let reservation = match InitialMpkReservation::new() {
                    Ok(reservation) => Arc::new(reservation),
                    Err(error) => {
                        eprintln!("[lind-mpk] failed to reserve initial memory: {error:#}");
                        state.terminate();
                        remove_cage(cage_id, &entry)?;
                        return Err(exec_error(&error, Errno::ENOMEM));
                    }
                };
                let base = reservation.base() as u64;
                *state = InitialMpkState::Reserved(reservation);
                return Ok(base);
            }
        }
        memory::mmap_result(unsafe {
            pkeys::cage_mmap_hook(
                cage_id,
                args.address as usize,
                args.length as usize,
                args.prot,
                args.flags & !(MAP_RUNTIME as i32),
                args.fd,
                args.offset,
            )
            .unwrap_or_else(|| {
                libc::mmap(
                    args.address as *mut libc::c_void,
                    args.length as usize,
                    args.prot,
                    args.flags & !(MAP_RUNTIME as i32),
                    args.fd,
                    args.offset,
                ) as usize
            }) as *mut libc::c_void
        })
    }

    fn do_mprotect(&self, _cage_id: CageId, args: &LindMprotectArgs) -> LindResult<()> {
        memory::mprotect(args)
    }

    fn do_munmap(&self, _cage_id: CageId, args: &LindMunmapArgs) -> LindResult<()> {
        memory::munmap(args)
    }

    fn do_duplicate_mapping(&self, args: &LindDuplicateMappingArgs) -> LindResult<()> {
        let key = pkeys::key_for_addr(args.destination_address as usize)
            .ok_or(LindError::Other(Errno::EINVAL))?;
        memory::duplicate_host_mapping(
            args,
            |mapping| self.do_mmap(args.destination_cage_id, mapping, false),
            |address, length, prot| {
                pkeys::tag(address as usize, length as usize, prot, key).map_err(|error| {
                    eprintln!("[lind-mpk] failed to tag fork mapping: {error}");
                    LindError::Other(error.raw_os_error()
                        .and_then(|code| Errno::from_discriminant(code).ok())
                        .unwrap_or(Errno::EIO))
                })
            },
        )
    }
}

impl<T> LindAbiConversion<T> for MpkRuntime {
    fn get_runtime_from_lind(
        &self,
        _abi: AbiDescriptor,
        _input: *const T,
        _output: LocalBuffer,
    ) -> LindResult<()> {
        unsupported()
    }

    fn get_lind_from_runtime(
        &self,
        _abi: AbiDescriptor,
        _input: ConstLocalBuffer,
        _output: *mut T,
    ) -> LindResult<()> {
        unsupported()
    }
}

impl LindIovecAccess for MpkRuntime {
    fn set_iovec_base(
        &self,
        _abi: AbiDescriptor,
        _iovec: LocalBuffer,
        _index: usize,
        _new_guest_address: GuestAddress,
    ) -> LindResult<()> {
        unsupported()
    }

    fn set_guest_iovec_base(
        &self,
        _abi: AbiDescriptor,
        _owner_cage_id: CageId,
        _iovec_address: GuestAddress,
        _index: usize,
        _new_guest_address: GuestAddress,
    ) -> LindResult<()> {
        unsupported()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::RuntimeInfo::{LindAllocateTlsResult, MpkImage, mpk_running_cage};
    use std::time::{Duration, Instant};

    unsafe extern "C" fn unused_allocate_tls(_: *mut LindAllocateTlsResult) -> libc::c_int {
        0
    }

    #[test]
    fn cage_lifecycle_is_independent_and_stale_handles_cannot_remove_replacements() {
        let id = (MAX_CAGEID - 9) as CageId;
        let other_id = (MAX_CAGEID - 10) as CageId;
        let entry = Arc::new(MpkCage::new(InitialMpkState::Reserving));
        let mut state = entry.lifecycle.write().unwrap();
        assert!(insert_mpk_cage(id, Arc::clone(&entry)).is_ok());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let args = LindInitArgs {
                argv: LindArgVec::Host(vec![b"unused".to_vec()]),
                envp: LindArgVec::Host(vec![]),
                options: None,
            };
            ready_tx.send(()).unwrap();
            done_tx
                .send(MpkRuntime.init_cage(id, "unused", &args, false))
                .unwrap();
        });
        ready_rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&entry) < 3 {
            assert!(Instant::now() < deadline, "worker did not look up the cage");
            std::thread::yield_now();
        }
        let args = LindInitArgs {
            argv: LindArgVec::Host(vec![b"unused".to_vec()]),
            envp: LindArgVec::Host(vec![]),
            options: None,
        };
        assert_eq!(
            MpkRuntime.init_cage(other_id, "unused", &args, false),
            Err(LindError::Other(Errno::ENOENT))
        );
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        state.terminate();
        assert!(remove_mpk_cage(id, &entry));
        let replacement = Arc::new(MpkCage::new(InitialMpkState::Reserving));
        assert!(insert_mpk_cage(id, Arc::clone(&replacement)).is_ok());
        assert!(!remove_mpk_cage(id, &entry));
        drop(state);
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(LindError::Other(Errno::ENOENT))
        );
        assert!(Arc::ptr_eq(&mpk_cage(id).unwrap(), &replacement));
        assert!(remove_mpk_cage(id, &replacement));
        worker.join().unwrap();
    }

    #[test]
    fn teardown_removes_cage_after_startup_worker_panics() {
        let id = (MAX_CAGEID - 11) as CageId;
        let entry = Arc::new(MpkCage::new(InitialMpkState::Starting));
        assert!(insert_mpk_cage(id, Arc::clone(&entry)).is_ok());
        let worker_entry = Arc::clone(&entry);
        assert!(
            std::thread::spawn(move || {
                let _state = worker_entry.lifecycle.write().unwrap();
                panic!("simulated startup panic");
            })
            .join()
            .is_err()
        );
        MpkRuntime.terminate_cage(id).unwrap();
        assert!(matches!(
            *entry
                .lifecycle
                .read()
                .unwrap_or_else(|error| error.into_inner()),
            InitialMpkState::Terminated { .. }
        ));
        let replacement = Arc::new(MpkCage::new(InitialMpkState::Reserving));
        assert!(insert_mpk_cage(id, Arc::clone(&replacement)).is_ok());
        assert!(!remove_mpk_cage(id, &entry));
        assert!(remove_mpk_cage(id, &replacement));
    }

    #[test]
    fn teardown_waits_for_threads_without_blocking_cage_lookups() {
        let id = (MAX_CAGEID - 13) as CageId;
        let threads = Arc::new(cage::RwLock::new(std::collections::HashMap::new()));
        let entry = Arc::new(MpkCage::new(InitialMpkState::Running {
            image: MpkImage {
                loader_cage_handle: std::ptr::null_mut(),
                loader_libc_handle: std::ptr::null_mut(),
                dl_allocate_tls: unused_allocate_tls,
                pid: 0,
                memory_base: std::ptr::null_mut(),
                memory_size: 0,
                pkru: 0,
            },
            threads: Arc::clone(&threads),
        }));
        assert!(insert_mpk_cage(id, Arc::clone(&entry)).is_ok());
        let thread_guard = threads.write();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            done_tx.send(MpkRuntime.terminate_cage(id)).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(*entry.lifecycle.read().unwrap(), InitialMpkState::Terminating) {
            assert!(Instant::now() < deadline, "teardown did not begin");
            std::thread::yield_now();
        }
        assert!(mpk_running_cage(id).is_none());
        let (other_tx, other_rx) = mpsc::channel();
        let other = std::thread::spawn(move || {
            other_tx.send(MpkRuntime.terminate_cage(id)).unwrap();
        });
        assert!(matches!(
            other_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(thread_guard);
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(()));
        assert_eq!(other_rx.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(()));
        assert!(mpk_cage(id).is_none());
        worker.join().unwrap();
        other.join().unwrap();
    }
}
