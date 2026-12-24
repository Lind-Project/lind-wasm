//! Wasm implementation of the draft Lind-IF.
//!
//! Core drives clone (`duplicate_cage`/`duplicate_thread`), exec
//! (`init_cage`, `create_thread`, `apply_staging_cage`) and exit
//! (`terminate_thread`, `terminate_cage`) through this interface. The initial
//! cage's reserved memory and prepared image are owned by this runtime.

use crate::staging::StagingTable;
use crate::cage_table::CageTable;
use crate::{memory, signal, unsupported};
use lind_if::{
    AbiDescriptor, CageId, ConstLocalBuffer, Errno, GuestAddress, HandlerReturn, HostAddress,
    LindAbiConversion, LindArgVec, LindCloneArgs, LindError, LindHandlerCall, LindInitArgs,
    LindDuplicateMappingArgs, LindIovecAccess, LindMmapArgs, LindMprotectArgs, LindMunmapArgs,
    LindResult, LindRuntime, LindThreadDuplicateArgs, LocalBuffer, ThreadDuplicateMode, ThreadId,
    VmmapCopier,
};
use std::sync::{Arc, RwLock};
use sysdefs::constants::fs_const::MAP_RUNTIME;
use sysdefs::constants::lind_platform_const::{MAX_CAGEID, get_stack_arena_base, unset_stack_arena_base};
use typemap::datatype_conversion::sc_convert_ptr_to_host;
use wasmtime_lind_multi_process::{
    PreparedExec, THREAD_START_ID, clone_syscall, exec_apply, exec_release, exit_thread,
    prepare_exec, release_cage_contexts,
};
use crate::image::ImageKind;

/// Exec images loaded by `init_cage` until `apply_staging_cage` replaces the
/// target's image with them.
static STAGED_EXECS: StagingTable<PreparedExec> = StagingTable::new();

/// Startup and teardown state for an initially created Wasm cage.
///
/// The variants own only the resources needed at each stage. Keeping those
/// resources here avoids combinations such as a running cage still holding an
/// unstarted image. The base address is retained across multiple variants while
/// ownership of the other resources changes.
///
/// Normal transitions are `Reserving -> Reserved -> Prepared -> Running ->
/// Terminated`. A cage can also be terminated before it starts, and reservation
/// or thread-spawn failure transitions directly to `Terminated`. These are
/// ownership/state changes, not copies or relocations of guest memory.
///
/// The cage's lifecycle lock serializes these transitions; it is not held
/// throughout guest execution. Forked cages transition directly from Reserved
/// to Running; staged exec images use a separate path.
enum LifecycleState {
    /// The table entry is installed while the engine and memory are reserved.
    /// The lifecycle write lock remains held until this state changes.
    Reserving,
    /// Base host address, engine, and shared linear memory reserved for the cage.
    /// Image preparation can be retried if it fails.
    Reserved(HostAddress, wasmtime::Engine, wasmtime::SharedMemory),
    /// Base host address, prepared image, and host worker stack size in bytes.
    /// The image remains here until it is handed to the initial worker.
    Prepared(HostAddress, super::execute::PreparedWasm, usize),
    /// Base host address after the image has been handed to the worker.
    /// This state is set before spawning; a spawn failure terminates the entry.
    Running(HostAddress),
    /// No new work may start through this entry. Stale `Arc` handles can still
    /// observe this state after the entry is removed from the table. Also used
    /// temporarily to protect a forked cage's ID during context cleanup.
    Terminated,
}

struct WasmCage {
    lifecycle: RwLock<LifecycleState>,
}

/// Holds runtime-owned state for each Wasm cage. Transitions
/// transfer ownership of the prepared image to the worker; they do not copy
/// or relocate the guest's linear memory.
static INITIAL_CAGES: CageTable<WasmCage> = CageTable::new();
static PENDING_FORKS: CageTable<Arc<dyn VmmapCopier>> = CageTable::new();

fn remove_initial_cage(cage_id: CageId, entry: &Arc<WasmCage>) -> LindResult<()> {
    if INITIAL_CAGES.remove_if_same(cage_id, entry) {
        Ok(())
    } else {
        eprintln!("[lind-wasm] initial cage {cage_id} changed during cleanup");
        Err(LindError::Other(Errno::EIO))
    }
}

/// Wasmtime runtime using this runtime's host context and configuration.
pub struct WasmRuntime;

impl WasmRuntime {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for WasmRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl LindRuntime for WasmRuntime {
    fn init_runtime(&self, args: &lind_if::LindInitRuntimeArgs) -> LindResult<()> {
        super::execute::init_runtime(args)
    }

    fn belongs_to_runtime(&self, exe_path: &str) -> LindResult<bool> {
        // Wasm handles interpreter scripts: `prepare_exec` resolves the
        // interpreter named by the shebang.
        Ok(matches!(
            crate::image::classify(exe_path),
            ImageKind::Wasm | ImageKind::CWasm | ImageKind::Script
        ))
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
        Ok(AbiDescriptor::Wasm32)
    }

    fn reservation_size(&self) -> LindResult<u64> {
        Ok(1u64 << 32)
    }

    fn guest_address_bits(&self) -> LindResult<u8> {
        Ok(32)
    }

    fn init_cage(
        &self,
        cage_id: CageId,
        exe_path: &str,
        init_args: &LindInitArgs,
        is_staging: bool,
    ) -> LindResult<()> {
        if !is_staging {
            let entry = INITIAL_CAGES.get(cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
            let mut initial = entry.lifecycle.write().unwrap();
            let (base, engine, memory) = match &*initial {
                //regular execution assumes the cage is in the Reserved state. 
                //This means that its mmemory arena has been reserved with do_mmap.
                LifecycleState::Reserved(base, engine, memory) => {
                    (*base, engine.clone(), memory.clone())
                }
                LifecycleState::Terminated => return Err(LindError::Other(Errno::ENOENT)),
                _ => return Err(LindError::Other(Errno::EBUSY)),
            };
            let (image, stack_size) =
                super::execute::prepare_initial(cage_id, exe_path, init_args, engine, memory)?;
            *initial = LifecycleState::Prepared(base, image, stack_size);
            return Ok(());
        }
        if init_args.options.is_some() {
            return Err(LindError::Other(Errno::ENOSYS));
        }
        let (LindArgVec::Guest(argv), LindArgVec::Guest(envp)) = (&init_args.argv, &init_args.envp)
        else {
            // Staged exec only accepts guest vectors.
            return unsupported();
        };
        // Load the module now so that a failing exec returns its errno to the
        // old image, which stays untouched.
        let image = prepare_exec(
            exe_path.to_owned(),
            sc_convert_ptr_to_host(argv.address, argv.cage_id),
            sc_convert_ptr_to_host(envp.address, envp.cage_id),
        )
        .map_err(|errno| LindError::from_errno_return(-errno))?;
        STAGED_EXECS.insert(cage_id, image)
    }

    fn apply_staging_cage(
        &self,
        staging_id: CageId,
        target_cage_id: CageId,
        commit: lind_if::ExecCommit,
    ) -> LindResult<()> {
        match threei::get_cage_runtime(target_cage_id) {
            Some(threei::threei_const::RUNTIME_TYPE_WASMTIME) => {}
            Some(_) => return Err(LindError::Other(Errno::ENOSYS)),
            None => return Err(LindError::Other(Errno::ESRCH)),
        }
        let staged = STAGED_EXECS
            .take(staging_id)
            .ok_or(LindError::Other(Errno::EINVAL))?;
        if staged.main_thread.is_none() {
            return Err(LindError::Other(Errno::EINVAL));
        }
        // Point of no return: unwinds the target's old image on the calling
        // thread (its main thread context) and, once the unwind finished,
        // instantiates the staged module and runs its entry point as the
        // initial thread. The target must be a Wasm cage; switching runtimes
        // on exec is not supported (see lind-boot's exec shim).
        let ret = exec_apply::<super::host::HostCtx, super::WasmConfig>(
            target_cage_id,
            staged.image,
            commit,
        );
        if ret < 0 {
            return Err(LindError::from_errno_return(ret));
        }
        Ok(())
    }

    fn release_exec_image(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        handoff: lind_if::ExecHandoff,
    ) -> LindResult<()> {
        if threei::get_cage_runtime(cage_id) != Some(threei::threei_const::RUNTIME_TYPE_WASMTIME) {
            return Err(LindError::Other(Errno::ESRCH));
        }
        // The initial-image entry is dropped before Core starts the next
        // runtime, so a later Wasm image can reserve this cage again.
        let handoff: lind_if::ExecHandoff = Box::new(move |thread_id| {
            if let Err(error) = WasmRuntime.terminate_cage(cage_id) {
                eprintln!("[lind-wasm] cage {cage_id} release for exec failed: {error:?}");
            }
            handoff(thread_id)
        });
        // Starts an Asyncify unwind of the calling thread; the release and
        // the handoff run once it finished (`LindCtx::release_exec`).
        let ret = exec_release::<super::host::HostCtx, super::WasmConfig>(
            cage_id,
            thread_id as u64,
            handoff,
        );
        if ret < 0 {
            return Err(LindError::from_errno_return(ret));
        }
        Ok(())
    }

    fn duplicate_cage(
        &self,
        cage_id: CageId,
        new_cage_id: CageId,
        copier: Arc<dyn VmmapCopier>,
    ) -> LindResult<()> {
        if cage_id == new_cage_id {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let entry = INITIAL_CAGES.get(new_cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let state = entry.lifecycle.read().unwrap();
        if !matches!(*state, LifecycleState::Reserved(..)) {
            return Err(LindError::Other(Errno::EBUSY));
        }
        PENDING_FORKS
            .insert_if_absent(new_cage_id, Arc::new(copier))
            .map_err(|_| LindError::Other(Errno::EBUSY))
    }

    fn terminate_cage(&self, cage_id: CageId) -> LindResult<()> {
        PENDING_FORKS.remove(cage_id);
        // A staging cage only holds its loaded module.
        if STAGED_EXECS.take(cage_id).is_some() {
            return Ok(());
        }
        if cage_id >= MAX_CAGEID as u64 {
            release_cage_contexts(cage_id);
            return Ok(());
        }
        let entry = match INITIAL_CAGES.get(cage_id) {
            Some(entry) => entry,
            None => {
                let placeholder = Arc::new(WasmCage {
                    lifecycle: RwLock::new(LifecycleState::Terminated),
                });
                let placeholder_state = placeholder.lifecycle.write().unwrap();
                match INITIAL_CAGES.insert_if_absent(cage_id, Arc::clone(&placeholder)) {
                    Ok(()) => {
                        // Forked cages have no initial-image entry. Keep the ID
                        // occupied while their runtime contexts are released.
                        release_cage_contexts(cage_id);
                        remove_initial_cage(cage_id, &placeholder)?;
                        drop(placeholder_state);
                        return Ok(());
                    }
                    Err(entry) => entry,
                }
            }
        };
        let mut state = entry.lifecycle.write().unwrap();
        let previous = std::mem::replace(&mut *state, LifecycleState::Terminated);
        let result = match previous {
            LifecycleState::Reserved(..) => Ok(()),
            LifecycleState::Prepared(..) => {
                if get_stack_arena_base(cage_id as usize).is_some() {
                    unset_stack_arena_base(cage_id as usize).map_err(|error| {
                        eprintln!("[lind-wasm] cannot release grate stack arena: {error}");
                        LindError::Other(Errno::EIO)
                    })
                } else {
                    Ok(())
                }
            }
            LifecycleState::Running(_) => {
                // Core calls this after the cage's last thread exits.
                release_cage_contexts(cage_id);
                Ok(())
            }
            LifecycleState::Terminated => return Ok(()),
            LifecycleState::Reserving => unreachable!("reservation holds the lifecycle lock"),
        };
        remove_initial_cage(cage_id, &entry)?;
        result
    }

    fn create_thread(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        args: &LindCloneArgs,
    ) -> LindResult<()> {
        // Only the initial thread of a staged exec image. The new instance's
        // entry point runs as THREAD_START_ID on the execing host thread once
        // `apply_staging_cage` unwound the old image; entry and stack come
        // from the module.
        if thread_id != THREAD_START_ID as ThreadId {
            return Err(LindError::Other(Errno::EINVAL));
        }
        if STAGED_EXECS.set_main_thread(cage_id, thread_id)? {
            return Ok(());
        }
        if args.flags != 0 || args.stack.is_some() || args.tls.is_some() {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let entry = INITIAL_CAGES.get(cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let mut state = entry.lifecycle.write().unwrap();
        let base = match &*state {
            LifecycleState::Prepared(base, _, _) => *base,
            LifecycleState::Reserved(..) => return Err(LindError::Other(Errno::EINVAL)),
            LifecycleState::Running(_) | LifecycleState::Reserving => {
                return Err(LindError::Other(Errno::EBUSY));
            }
            LifecycleState::Terminated => return Err(LindError::Other(Errno::ENOENT)),
        };
        let LifecycleState::Prepared(_, image, stack_size) =
            std::mem::replace(&mut *state, LifecycleState::Running(base))
        else { unreachable!() };
        if let Err(error) = std::thread::Builder::new()
            .name(format!("wasm-{cage_id}-{thread_id}"))
            .stack_size(stack_size)
            .spawn(move || super::execute::run_initial(image, cage_id))
        {
            eprintln!("[lind-wasm] cannot spawn initial thread: {error}");
            *state = LifecycleState::Terminated;
            remove_initial_cage(cage_id, &entry)?;
            return Err(LindError::Other(Errno::EAGAIN));
        }
        Ok(())
    }

    fn duplicate_thread(
        &self,
        source_cage_id: CageId,
        source_thread_id: ThreadId,
        destination_cage_id: CageId,
        new_thread_id: ThreadId,
        args: &LindThreadDuplicateArgs,
    ) -> LindResult<()> {
        // `clone_syscall` derives fork vs. thread from the clone flags again and
        // treats a zero child cage as a thread clone.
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
                // 1. Require the source thread to be stopped by Core outside a
                //    syscall, with its interrupted Wasm state (epoch/signal
                //    preemption point) saved by the runtime.
                // 2. Snapshot the source memory and globals at that point
                //    (the same copy `fork_call` makes after an unwind).
                // 3. Build the child instance and resume it at the saved
                //    interruption point without injecting fork return values.
                // 4. Leave the source's saved state untouched so Core can
                //    restore its prior stop state.
                return unsupported();
            }
        };
        // A forked Wasm cage always starts as its initial thread.
        if child_cageid != 0 && new_thread_id != THREAD_START_ID as ThreadId {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let (Ok(parent_result), Ok(child_result)) = (
            i32::try_from(args.parent_result),
            i32::try_from(args.child_result),
        ) else {
            return Err(LindError::Other(Errno::EINVAL));
        };
        // Both continuations get their result on the Asyncify rewind.
        // Deviations:
        // - `set_parent_tid`/`set_child_tid` are unused: the thread path
        //   stores the new TID at `clone_args.child_tid` itself (glibc's
        //   CLONE_CHILD_CLEARTID address) and CLONE_PARENT_SETTID is not yet
        //   implemented.
        // - The fork itself runs after this returns, in the parent's deferred
        //   unwind callback (`fork_call`), so a CLONE_VFORK parent is held
        //   there via `cage::vfork_wait` rather than here.
        let fork_entry = if child_cageid != 0 {
            Some(INITIAL_CAGES.get(child_cageid).ok_or(LindError::Other(Errno::ENOENT))?)
        } else {
            None
        };
        let mut fork_state = fork_entry.as_ref().map(|entry| entry.lifecycle.write().unwrap());
        let fork_memory = if let Some(state) = fork_state.as_ref() {
            match &**state {
                LifecycleState::Reserved(_, _, memory) => Some(memory.clone()),
                LifecycleState::Terminated => return Err(LindError::Other(Errno::ENOENT)),
                _ => return Err(LindError::Other(Errno::EBUSY)),
            }
        } else {
            None
        };
        let copier = if child_cageid != 0 {
            Some(PENDING_FORKS.remove(child_cageid)
                .ok_or(LindError::Other(Errno::ENOENT))?.as_ref().clone())
        } else {
            None
        };
        let ret = clone_syscall::<super::host::HostCtx, super::WasmConfig>(
            args.clone_args.address,
            source_cage_id,
            source_thread_id as u64,
            child_cageid,
            new_thread_id,
            parent_result,
            child_result,
            fork_memory,
            copier,
        );
        if ret < 0 {
            return Err(LindError::from_errno_return(ret));
        }
        if let Some(state) = fork_state.as_mut() {
            match &**state {
                LifecycleState::Reserved(base, _, _) => **state = LifecycleState::Running(*base),
                _ => unreachable!("fork reservation is held through capture"),
            }
        }
        Ok(())
    }

    fn terminate_thread(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        status: i32,
    ) -> LindResult<()> {
        // `thread_id` must be the calling thread. `exit_thread` commits it
        // to exit by starting an Asyncify unwind and returns. The scheduling
        // point is the end of the unwind: there the thread is retired with
        // Core (`LindCore::thread_exited`) and its host thread returns the
        // status.
        // Terminating another thread is not supported. Implementation steps:
        // 1. Mark the thread for termination and interrupt it through its
        //    epoch (as exit_group's epoch_kill_all does).
        // 2. The interrupted thread unwinds and completes its exit as above.
        // 3. Wait until Core no longer lists the thread.
        exit_thread::<super::host::HostCtx, super::WasmConfig>(cage_id, thread_id as u64, status);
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
                let entry = Arc::new(WasmCage {
                    lifecycle: RwLock::new(LifecycleState::Reserving),
                });
                let mut state = entry.lifecycle.write().unwrap();
                if let Err(current) =
                    INITIAL_CAGES.insert_if_absent(cage_id, Arc::clone(&entry))
                {
                    drop(state);
                    let current_state = current.lifecycle.read().unwrap();
                    if matches!(*current_state, LifecycleState::Terminated) {
                        continue;
                    }
                    return Err(LindError::Other(Errno::EBUSY));
                }
                let (engine, memory) = match super::execute::reserve_initial() {
                    Ok(reservation) => reservation,
                    Err(error) => {
                        *state = LifecycleState::Terminated;
                        remove_initial_cage(cage_id, &entry)?;
                        return Err(error);
                    }
                };
                let base = memory.get_memory_base() as u64;
                *state = LifecycleState::Reserved(base, engine, memory);
                return Ok(base);
            }
        }
        memory::mmap_result(unsafe {
            libc::mmap(
                args.address as *mut libc::c_void,
                args.length as usize,
                args.prot,
                args.flags & !(MAP_RUNTIME as i32),
                args.fd,
                args.offset,
            )
        })
    }

    fn do_mprotect(&self, _cage_id: CageId, args: &LindMprotectArgs) -> LindResult<()> {
        memory::mprotect(args)
    }

    fn do_munmap(&self, _cage_id: CageId, args: &LindMunmapArgs) -> LindResult<()> {
        memory::munmap(args)
    }

    fn do_duplicate_mapping(&self, args: &LindDuplicateMappingArgs) -> LindResult<()> {
        memory::duplicate_host_mapping(
            args,
            |mapping| self.do_mmap(args.destination_cage_id, mapping, false),
            |address, length, prot| memory::mprotect(&LindMprotectArgs { address, length, prot }),
        )
    }
}

impl<S> LindAbiConversion<S> for WasmRuntime {
    fn get_runtime_from_lind(
        &self,
        _abi: AbiDescriptor,
        _input: *const S,
        _output: LocalBuffer,
    ) -> LindResult<()> {
        unsupported()
    }

    fn get_lind_from_runtime(
        &self,
        _abi: AbiDescriptor,
        _input: ConstLocalBuffer,
        _output: *mut S,
    ) -> LindResult<()> {
        unsupported()
    }
}

impl LindIovecAccess for WasmRuntime {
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
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn fork_reservation_is_compatible_with_parent_engine() {
        let runtime = WasmRuntime::new();
        let args = lind_if::LindInitRuntimeArgs {
            cage_manager: Arc::new(lind_if::LindCageManager::new(0)),
            debug: false,
            enable_fpcast: false,
            wasmtime_backtrace: false,
            no_interpose: false,
            internal_memory_reservation: 0,
        };
        runtime.init_runtime(&args).unwrap();
        let (parent_engine, _parent_memory) = super::super::execute::reserve_initial().unwrap();
        let (child_engine, child_memory) = super::super::execute::reserve_initial().unwrap();
        assert!(wasmtime::Engine::same(&parent_engine, &child_engine));
        let base = child_memory.get_memory_base();
        let mut store = wasmtime::Store::new(&parent_engine, ());
        let snapshot = Some((
            "env".to_string(),
            "memory".to_string(),
            wasmtime::ClonedMemory::Thread(child_memory),
        ));
        let (_, _, _, linked_base) = wasmtime::Linker::new_child_linker(
            &mut store,
            &parent_engine,
            &mut None,
            &Vec::new(),
            &Vec::new(),
            &snapshot,
        ).unwrap();
        assert_eq!(linked_base, Some(base));
    }

    #[test]
    fn initial_lifecycle_serializes_per_cage() {
        const FIRST: CageId = (MAX_CAGEID - 2) as CageId;
        const SECOND: CageId = (MAX_CAGEID - 1) as CageId;
        let entry = Arc::new(WasmCage {
            lifecycle: RwLock::new(LifecycleState::Reserving),
        });
        let mut guard = entry.lifecycle.write().unwrap();
        assert!(INITIAL_CAGES.insert_if_absent(FIRST, Arc::clone(&entry)).is_ok());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let args = LindInitArgs {
                argv: LindArgVec::Host(vec![]),
                envp: LindArgVec::Host(vec![]),
                options: None,
            };
            ready_tx.send(()).unwrap();
            result_tx
                .send(WasmRuntime::new().init_cage(FIRST, "unused", &args, false))
                .unwrap();
        });
        ready_rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&entry) < 3 {
            assert!(Instant::now() < deadline, "worker did not look up the cage");
            std::thread::yield_now();
        }

        let (other_tx, other_rx) = mpsc::channel();
        let other = std::thread::spawn(move || {
            let args = LindInitArgs {
                argv: LindArgVec::Host(vec![]),
                envp: LindArgVec::Host(vec![]),
                options: None,
            };
            other_tx
                .send(WasmRuntime::new().init_cage(SECOND, "unused", &args, false))
                .unwrap();
        });
        assert_eq!(
            other_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(LindError::Other(Errno::ENOENT))
        );
        assert!(matches!(
            result_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        *guard = LifecycleState::Terminated;
        assert!(INITIAL_CAGES.remove_if_same(FIRST, &entry));
        let replacement = Arc::new(WasmCage {
            lifecycle: RwLock::new(LifecycleState::Terminated),
        });
        assert!(INITIAL_CAGES.insert_if_absent(FIRST, Arc::clone(&replacement)).is_ok());
        assert!(!INITIAL_CAGES.remove_if_same(FIRST, &entry));
        drop(guard);
        assert_eq!(
            result_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(LindError::Other(Errno::ENOENT))
        );
        assert!(Arc::ptr_eq(&INITIAL_CAGES.get(FIRST).unwrap(), &replacement));
        assert!(INITIAL_CAGES.remove_if_same(FIRST, &replacement));
        worker.join().unwrap();
        other.join().unwrap();
    }

    #[test]
    fn terminated_cage_handles_cannot_remove_reused_ids() {
        const ID: CageId = (MAX_CAGEID - 3) as CageId;
        let mut config = wasmtime::Config::new();
        config.wasm_threads(true);
        config.shared_memory(true);
        let engine = wasmtime::Engine::new(&config).unwrap();
        let memory_type = wasmtime::MemoryTypeBuilder::new()
            .shared(true)
            .min(0)
            .max(Some(1))
            .build()
            .unwrap();
        let memory = wasmtime::SharedMemory::new(&engine, memory_type).unwrap();
        let old = Arc::new(WasmCage {
            lifecycle: RwLock::new(LifecycleState::Reserved(
                memory.get_memory_base() as u64,
                engine,
                memory,
            )),
        });
        assert!(INITIAL_CAGES.insert_if_absent(ID, Arc::clone(&old)).is_ok());

        WasmRuntime::new().terminate_cage(ID).unwrap();
        assert!(matches!(*old.lifecycle.read().unwrap(), LifecycleState::Terminated));
        let replacement = Arc::new(WasmCage {
            lifecycle: RwLock::new(LifecycleState::Reserving),
        });
        assert!(INITIAL_CAGES.insert_if_absent(ID, Arc::clone(&replacement)).is_ok());
        assert!(!INITIAL_CAGES.remove_if_same(ID, &old));
        assert!(Arc::ptr_eq(&INITIAL_CAGES.get(ID).unwrap(), &replacement));
        assert!(INITIAL_CAGES.remove_if_same(ID, &replacement));
    }

    #[test]
    fn reservation_waits_for_termination_before_reusing_id() {
        const ID: CageId = (MAX_CAGEID - 4) as CageId;
        let old = Arc::new(WasmCage {
            lifecycle: RwLock::new(LifecycleState::Terminated),
        });
        let guard = old.lifecycle.write().unwrap();
        assert!(INITIAL_CAGES.insert_if_absent(ID, Arc::clone(&old)).is_ok());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let args = LindMmapArgs {
                address: 0,
                length: 1u64 << 32,
                prot: libc::PROT_NONE,
                flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                fd: -1,
                offset: 0,
            };
            ready_tx.send(()).unwrap();
            result_tx.send(WasmRuntime::new().do_mmap(ID, &args, true)).unwrap();
        });
        ready_rx.recv().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&old) < 3 {
            assert!(Instant::now() < deadline, "reservation did not look up the cage");
            std::thread::yield_now();
        }
        assert!(matches!(
            result_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(INITIAL_CAGES.remove_if_same(ID, &old));
        drop(guard);
        match result_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Ok(_) => WasmRuntime::new().terminate_cage(ID).unwrap(),
            Err(error) => assert_eq!(error, LindError::Other(Errno::ENODEV)),
        }
        worker.join().unwrap();
    }
}
