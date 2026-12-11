//! Initial-image LFI implementation of Lind-IF and syscall dispatch to 3i.
//!
//! LFI owns its reservation; guest mappings are coordinated through 3i.
//! Same-cage pthread clones run in independent host workers with copied LFI
//! contexts. Fork, staging/exec, signal delivery and LFI grate invocation
//! remain unsupported. Termination is cooperative at syscall boundaries; it
//! cannot interrupt a guest spinning without syscalls.

use super::*;
#[path = "bootstrap.rs"]
mod bootstrap;
use crate::cage_table::CageTable;
use crate::unsupported;
use ::lind_if::{
    AbiDescriptor, CageId, Errno, GuestAddress, HandlerReturn, HostAddress, LindArgVec,
    LindCloneArgs, LindError, LindHandlerCall, LindInitArgs, LindMmapArgs,
    LindMprotectArgs, LindMunmapArgs, LindResult, LindRuntime, LindThreadDuplicateArgs,
    ThreadDuplicateMode, ThreadId,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::{CStr, CString},
    ptr::NonNull,
    sync::{
        Arc, Barrier, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering},
    },
};
use sysdefs::constants::fs_const::MAP_RUNTIME;
use sysdefs::constants::lind_platform_const::{
    RAWPOSIX_CAGEID, RUNTIME_TYPE_LFI, UNUSED_ARG, UNUSED_ID,
};
use sysdefs::data::sys_struct::CloneArgStruct;

const STACK_SIZE: usize = 2 * 1024 * 1024;

/* ############################# Runtime Data Structures ############################# */

/// Register a static instance with [`LfiRuntime::register`] after Core has
/// created the cage and selected `RUNTIME_TYPE_LFI`. `init_cage` accepts a
/// verified x86-64 static-PIE image and host-owned argument vectors;
/// `create_thread` starts its initial thread without waiting for execution.
pub struct LfiRuntime {
    cages: CageTable<Mutex<LindLfiCage>>,
    lifecycle: Mutex<()>, //FIXME: Why is this Mutex needed?
    manager: OnceLock<Arc<::lind_if::LindCageManager>>,
}

impl LfiRuntime {
    pub const fn new() -> Self {
        Self {
            cages: CageTable::new(),
            lifecycle: Mutex::new(()),
            manager: OnceLock::new(),
        }
    }

    /// Register the runtime and Core's retirement service before any worker runs.
    pub fn register(&'static self) {
        cage::register_runtime(RUNTIME_TYPE_LFI, self);
        ::lind_if::register_core(&cage::CORE);
    }
}

impl Default for LfiRuntime {
    fn default() -> Self {
        Self::new()
    }
}

struct LindLfiCage {
    core: NonNull<LFIEngine>,
    sandbox: NonNull<LFIBox>,
    first_thread_entry: usize,
    stack_pointer: usize,
    initialized: bool,
    main_thread: Option<ThreadId>, //FIXME: Is this really needed?
    threads: HashMap<ThreadId, Arc<LindLfiThread>>,
    manager: Option<Arc<::lind_if::LindCageManager>>,
}

// After insertion, native handles are accessed under the cage mutex. Drop runs
// only after the table and all worker references release the cage.
unsafe impl Send for LindLfiCage {}

impl Drop for LindLfiCage {
    fn drop(&mut self) {
        unsafe {
            lfi_box_free(self.sandbox.as_ptr());
            lfi_free(self.core.as_ptr());
        }
    }
}

struct LindLfiThread {
    context: AtomicPtr<LFIContext>,
    entry: usize,
    running: AtomicBool,
    requested_exit_status: Mutex<Option<i32>>,
    epoch: AtomicU64,
    clear_child_tid: AtomicU64,
}

impl LindLfiThread {
    fn new(
        context: NonNull<LFIContext>,
        entry: usize,
        clear_child_tid: Option<GuestAddress>,
    ) -> Arc<Self> {
        Arc::new(Self {
            context: AtomicPtr::new(context.as_ptr()),
            entry,
            running: AtomicBool::new(true),
            requested_exit_status: Mutex::new(None),
            epoch: AtomicU64::new(0),
            clear_child_tid: AtomicU64::new(clear_child_tid.unwrap_or(0)),
        })
    }

    fn run(&self) -> i32 {
        // Only the owning worker runs or releases this context. Other threads
        // share the control state, and Drop cannot run while the worker holds an Arc.
        let context = NonNull::new(self.context.load(Ordering::Acquire))
            .expect("LFI thread context already consumed");
        unsafe { lfi_ctx_run(context.as_ptr(), self.entry) }
    }

    fn release_context(&self) {
        let context = self.context.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !context.is_null() {
            unsafe { lfi_ctx_free(context) };
        }
    }
}

impl Drop for LindLfiThread {
    fn drop(&mut self) {
        self.release_context();
    }
}

struct ActiveThread {
    cage_id: CageId,
    thread_id: ThreadId,
    thread: Arc<LindLfiThread>,
}

thread_local! {
    static ACTIVE: RefCell<Option<ActiveThread>> = const { RefCell::new(None) };
}

/* ############################# helper functions ############################# */

fn library_error(operation: &str, errno: Errno) -> LindError {
    unsafe {
        let message = lfi_errmsg();
        if message.is_null() {
            eprintln!("[lind-lfi] {operation} failed (LFI error {})", lfi_errno());
        } else {
            eprintln!(
                "[lind-lfi] {operation} failed: {}",
                CStr::from_ptr(message).to_string_lossy()
            );
        }
    }
    LindError::Other(errno)
}

fn host_strings(vector: &LindArgVec) -> LindResult<Vec<CString>> {
    let LindArgVec::Host(strings) = vector else {
        return unsupported();
    };
    // LFI otherwise silently truncates these vectors and strings.
    if strings.len() > 1024 || strings.iter().any(|string| string.len() > 1024) {
        return Err(LindError::Other(Errno::EBIG));
    }
    strings
        .iter()
        .map(|string| CString::new(string.as_slice()).map_err(|_| LindError::Other(Errno::EINVAL)))
        .collect()
}

fn range_has_protection(
    sandbox: *mut LFIBox,
    address: usize,
    size: usize,
    protection: i32,
) -> bool {
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 || size == 0 || !unsafe { lfi_box_bufvalid(sandbox, address, size) } {
        return false;
    }
    let page_size = page_size as usize;
    let Some(end) = address.checked_add(size) else {
        return false;
    };
    let mut page = address - address % page_size;
    while page < end {
        let mut info = LFIMapInfo::default();
        if !unsafe { lfi_box_mquery(sandbox, page, &mut info) }
            || info.prot & protection != protection
        {
            return false;
        }
        let Some(next) = page.checked_add(page_size) else {
            return false;
        };
        page = next;
    }
    true
}

enum SyscallOutcome {
    Return(i64),
    Exit(i32),
}

extern "C" fn arch_prctl(
    cage_id: u64,
    code: u64, _: u64, address: u64, _: u64,
    _: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
) -> i64 {
    ACTIVE.with(|active| {
        let active = active.borrow();
        let Some(active) = active.as_ref().filter(|active| active.cage_id == cage_id) else {
            return -(libc::ESRCH as i64);
        };
        let ctx = active.thread.context.load(Ordering::Acquire);
        if ctx.is_null() {
            return -(libc::ESRCH as i64);
        }
        match code {
            0x1002 => {
                unsafe { lfi_ctx_set_tp(ctx, address) };
                0
            }
            0x1003 => {
                let tp = unsafe { lfi_ctx_get_tp(ctx) };
                let copied = unsafe {
                    lfi_box_copyto_checked(lfi_ctx_box(ctx), address as usize,
                                           (&tp as *const u64).cast(), size_of::<u64>())
                };
                if copied { 0 } else { -(libc::EFAULT as i64) }
            }
            _ => -(libc::EINVAL as i64),
        }
    })
}

extern "C" fn set_tid_address(
    cage_id: u64,
    address: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
    _: u64, _: u64, _: u64, _: u64, _: u64, _: u64,
) -> i64 {
    ACTIVE.with(|active| {
        let active = active.borrow();
        let Some(active) = active.as_ref().filter(|active| active.cage_id == cage_id) else {
            return -(libc::ESRCH as i64);
        };
        active.thread.clear_child_tid.store(address, Ordering::Release);
        i64::from(active.thread_id)
    })
}

//FIXME: Should we really implement custom prctl handling through register_handler? 
//Should we instead let RawPosix invoke arch_prctl on the runtime?
fn register_thread_syscalls(cage_id: CageId) -> LindResult<()> {
    for (number, handler) in [
        (libc::SYS_arch_prctl, arch_prctl as *const () as u64),
        (libc::SYS_set_tid_address, set_tid_address as *const () as u64),
    ] {
        let result = threei::register_handler(
            UNUSED_ID, RAWPOSIX_CAGEID, cage_id, number as u64, RUNTIME_TYPE_LFI,
            RAWPOSIX_CAGEID, handler, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG,
            UNUSED_ID, UNUSED_ARG, UNUSED_ID,
        );
        if result != 0 {
            eprintln!("[lind-lfi] registering syscall {number} for cage {cage_id} failed: {result}");
            return Err(LindError::Other(Errno::EIO));
        }
    }
    Ok(())
}

fn dispatch(ctx: *mut LFIContext) -> SyscallOutcome {
    ACTIVE.with(|active| {
        let active = active.borrow();
        let active = active.as_ref().expect("LFI syscall outside its worker");
        if let Some(status) = *active.thread.requested_exit_status.lock().unwrap() {
            return SyscallOutcome::Exit(status);
        }
        let (number, mut args) = unsafe {
            let regs = &*lfi_ctx_regs(ctx);
            (
                regs.rax,
                [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9],
            )
        };
        // Core's exit handlers require a Lind thread ID as their second argument.
        if number == libc::SYS_exit as u64 || number == libc::SYS_exit_group as u64 {
            args[1] = u64::from(active.thread_id);
        }
        let id = active.cage_id;
        let result = threei::make_syscall(
            id, number, 0, id, args[0], id, args[1], id, args[2], id, args[3], id, args[4], id,
            args[5], id,
        );
        match *active.thread.requested_exit_status.lock().unwrap() {
            Some(status) => SyscallOutcome::Exit(status),
            None => SyscallOutcome::Return(result),
        }
    })
}

unsafe extern "C" fn syscall_handler(ctx: *mut LFIContext) {
    // All Rust locks, borrows and 3i frames are gone before lfi_ctx_exit
    // transfers control back to the worker without unwinding this frame.
    match dispatch(ctx) {
        SyscallOutcome::Return(result) => unsafe {
            (*lfi_ctx_regs(ctx)).rax = result as u64;
        },
        SyscallOutcome::Exit(status) => unsafe { lfi_ctx_exit(ctx, status) },
    }
}

fn run_thread(
    state: Arc<Mutex<LindLfiCage>>,
    thread: Arc<LindLfiThread>,
    cage_id: CageId,
    thread_id: ThreadId,
    is_main_thread: bool,
) {
    cage::lind_signal_init(
        cage_id,
        thread.epoch.as_ptr(),
        thread_id as i32,
        is_main_thread,
    );
    ACTIVE.with(|active| {
        *active.borrow_mut() = Some(ActiveThread {
            cage_id,
            thread_id,
            thread: thread.clone(),
        });
    });
    let pending = *thread.requested_exit_status.lock().unwrap();
    let status = match pending {
        Some(status) => status,
        None => {
            cage::get_cage(cage_id)
                .expect("LFI cage disappeared before entry")
                .finish_initialization();
            thread.run()
        }
    };
    thread.release_context();
    ACTIVE.with(|active| {
        let retired = active.borrow_mut().take().unwrap();
        assert_eq!(retired.thread_id, thread_id);
    });
    thread.running.store(false, Ordering::Release);
    let address = thread.clear_child_tid.load(Ordering::Acquire);
    if address != 0 {
        let cage = state.lock().unwrap();
        let sandbox = cage.sandbox.as_ptr();
        let zero = 0i32;
        if unsafe {
            lfi_box_copyto_checked(
                sandbox,
                address as usize,
                (&zero as *const i32).cast(),
                size_of_val(&zero),
            )
        } {
            let host_address = unsafe { lfi_box_l2p(sandbox, address as usize) };
            let result = unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    host_address as *mut i32,
                    sysdefs::constants::sys_const::FUTEX_WAKE,
                    i32::MAX,
                )
            };
            if result < 0 {
                eprintln!(
                    "[lind-lfi] futex wake for clear-child-tid {address:#x} failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
    let manager = {
        let mut cage = state.lock().unwrap();
        cage.threads.remove(&thread_id);
        cage.manager.clone()
    };
    if is_main_thread {
        cage::cage_record_exit_status(cage_id, cage::ExitStatus::Exited(status));
    }
    let core_cage = cage::get_cage(cage_id).expect("LFI cage disappeared before retirement");
    drop(state);
    eprintln!("[lind-lfi] cage {cage_id} thread {thread_id} exited with status {status}");
    // Keep the thread state (including Core's epoch pointer) alive through retirement.
    if ::lind_if::core().thread_exited(cage_id, thread_id) {
        if let Some(manager) = manager {
            let exit_code = match *core_cage.final_exit_status.read() {
                Some(cage::ExitStatus::Exited(code)) => code,
                Some(cage::ExitStatus::Signaled(signal, _)) => 128 + signal,
                None => status,
            };
            manager.cage_exited(exit_code);
        }
    }
}

fn spawn_thread_worker(
    state: Arc<Mutex<LindLfiCage>>,
    thread: Arc<LindLfiThread>,
    cage_id: CageId,
    thread_id: ThreadId,
    is_main_thread: bool,
    start_gate: Option<Arc<Barrier>>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(format!("lfi-{cage_id}-{thread_id}"))
        .spawn(move || {
            if let Some(start_gate) = start_gate {
                start_gate.wait();
            }
            run_thread(state, thread, cage_id, thread_id, is_main_thread);
        })
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_syscalls_use_the_active_lfi_context() {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        unsafe {
            let engine = lfi_new(
                LFIOptions {
                    pagesize: page_size,
                    boxsize: 1usize << 32,
                    no_init_sigaltstack: true,
                    ..Default::default()
                },
                1,
            );
            assert!(!engine.is_null());
            let sandbox = lfi_box_new(engine);
            assert!(!sandbox.is_null());
            let context = NonNull::new(lfi_ctx_new(sandbox, std::ptr::null_mut())).unwrap();
            let thread = LindLfiThread::new(context, 0, None);
            ACTIVE.with(|active| {
                *active.borrow_mut() = Some(ActiveThread {
                    cage_id: 2200, thread_id: 23, thread: thread.clone(),
                });
            });
            register_thread_syscalls(2200).unwrap();
            let call = |number, a, b| threei::make_syscall(
                2200, number, 0, 2200, a, 2200, b, 2200,
                0, 2200, 0, 2200, 0, 2200, 0, 2200,
            );
            assert_eq!(call(libc::SYS_arch_prctl as u64, 0x1002, 0x1234), 0);
            assert_eq!(lfi_ctx_get_tp(context.as_ptr()), 0x1234);
            assert_eq!(call(libc::SYS_arch_prctl as u64, 0x1003, 0), -(libc::EFAULT as i64));
            assert_eq!(call(libc::SYS_set_tid_address as u64, 0x4560, 0), 23);
            assert_eq!(thread.clear_child_tid.load(Ordering::Acquire), 0x4560);
            threei::handler_table::_rm_cage_from_handler(2200);
            ACTIVE.with(|active| *active.borrow_mut() = None);
            drop(thread);
            lfi_box_free(sandbox);
            lfi_free(engine);
        }
    }

    #[test]
    fn thread_context_is_freed_before_shared_state_and_on_unstarted_drop() {
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(page_size > 0);
        let page_size = page_size as usize;
        unsafe {
            let engine = lfi_new(
                LFIOptions {
                    pagesize: page_size,
                    boxsize: 1usize << 32,
                    no_init_sigaltstack: true,
                    ..Default::default()
                },
                1,
            );
            assert!(!engine.is_null());
            let sandbox = lfi_box_new(engine);
            assert!(!sandbox.is_null());

            let make_thread = || {
                let context = NonNull::new(lfi_ctx_new(sandbox, std::ptr::null_mut())).unwrap();
                lfi_ctx_set_tp(context.as_ptr(), 0);
                let page = (*lfi_ctx_regs(context.as_ptr())).r15 as *mut libc::c_void;
                let mut resident = 0u8;
                assert_eq!(libc::mincore(page, page_size, &mut resident), 0);
                (LindLfiThread::new(context, 0, None), page)
            };
            let is_unmapped = |page| {
                let mut resident = 0u8;
                assert_eq!(libc::mincore(page, page_size, &mut resident), -1);
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ENOMEM)
                );
            };

            let (unstarted, page) = make_thread();
            drop(unstarted);
            is_unmapped(page);

            let (thread, page) = make_thread();
            let shared = thread.clone();
            thread.release_context();
            is_unmapped(page);
            lfi_box_free(sandbox);
            lfi_free(engine);
            drop(thread);
            drop(shared);
        }
    }
}

/* ############################# Lind-IF implementation ############################# */

impl LindRuntime for LfiRuntime {
    fn init_runtime(&self, args: &::lind_if::LindInitRuntimeArgs) -> LindResult<()> {
        let manager = self.manager.get_or_init(|| args.cage_manager.clone());
        if Arc::ptr_eq(manager, &args.cage_manager) {
            Ok(())
        } else {
            Err(LindError::Other(Errno::EBUSY))
        }
    }

    fn belongs_to_runtime(&self, _exe_path: &str) -> LindResult<bool> {
        unsupported()
    }

    fn get_host_address(&self, cage_id: CageId, address: GuestAddress) -> LindResult<HostAddress> {
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        let address = usize::try_from(address).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let sandbox = cage.sandbox.as_ptr();
        if !unsafe { lfi_box_ptrvalid(sandbox, address) } {
            return Err(LindError::Other(Errno::EFAULT));
        }
        Ok(unsafe { lfi_box_l2p(sandbox, address) } as u64)
    }

    fn get_guest_address(&self, cage_id: CageId, address: HostAddress) -> LindResult<GuestAddress> {
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        let address = usize::try_from(address).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let sandbox = cage.sandbox.as_ptr();
        let address = unsafe { lfi_box_p2l(sandbox, address) };
        if !unsafe { lfi_box_ptrvalid(sandbox, address) } {
            return Err(LindError::Other(Errno::EFAULT));
        }
        Ok(address as u64)
    }

    fn get_cage_abi(&self, cage_id: CageId) -> LindResult<AbiDescriptor> {
        self.cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        Ok(AbiDescriptor::LinuxX86_64)
    }

    fn reservation_size(&self) -> LindResult<u64> {
        Ok(1u64 << 32)
    }

    fn guest_address_bits(&self) -> LindResult<u8> {
        Ok(64)
    }

    fn init_cage(
        &self,
        cage_id: CageId,
        exe_path: &str,
        args: &LindInitArgs,
        is_staging: bool,
    ) -> LindResult<()> {
        if is_staging {
            return unsupported();
        }
        let argv = host_strings(&args.argv)?;
        let envp = host_strings(&args.envp)?;
        let bytes: usize = argv
            .iter()
            .chain(&envp)
            .map(|string| string.as_bytes_with_nul().len() + size_of::<usize>())
            .sum();
        // Leave room for LFI's auxv, pointer terminators and stack randomization.
        if bytes > STACK_SIZE - 16 * 1024 {
            return Err(LindError::Other(Errno::EBIG));
        }
        CString::new(exe_path).map_err(|_| LindError::Other(Errno::EINVAL))?;
        let data = std::fs::read(exe_path).map_err(|error| {
            eprintln!("[lind-lfi] cannot read {exe_path}: {error}");
            LindError::Other(
                error
                    .raw_os_error()
                    .and_then(|code| Errno::from_discriminant(code).ok())
                    .unwrap_or(Errno::EIO),
            )
        })?;
        let elf = goblin::elf::Elf::parse(&data).map_err(|error| {
            eprintln!("[lind-lfi] invalid ELF {exe_path}: {error}");
            LindError::Other(Errno::ENOEXEC)
        })?;
        if !elf.is_64
            || !elf.little_endian
            || elf.header.e_machine != goblin::elf::header::EM_X86_64
            || elf.header.e_type != goblin::elf::header::ET_DYN
            || elf.interpreter.is_some()
        {
            return Err(LindError::Other(Errno::ENOEXEC));
        }
        let _lifecycle = self.lifecycle.lock().unwrap();
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let sandbox = {
            let cage = state.lock().unwrap();
            if cage.initialized {
                return Err(LindError::Other(Errno::EBUSY));
            }
            cage.sandbox.as_ptr()
        };
        unsafe {
            let info = lfi_box_info(sandbox);
            bootstrap::guard(cage_id, info.base, info.min - info.base)?;
            bootstrap::guard(cage_id, info.max, info.base + info.size - info.max)?;
            match bootstrap::load(cage_id, sandbox, info, &data, &elf, &argv, &envp) {
                Ok((first_thread_entry, stack_pointer)) => {
                    let mut cage = state.lock().unwrap();
                    cage.first_thread_entry = first_thread_entry;
                    cage.stack_pointer = stack_pointer;
                    cage.initialized = true;
                }
                Err(error) => return Err(error),
            }
        }
        register_thread_syscalls(cage_id)
    }

    fn create_thread(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        args: &LindCloneArgs,
    ) -> LindResult<()> {
        if thread_id > i32::MAX as u32
            || args.flags != 0
            || args.stack.is_some()
            || args.tls.is_some()
        {
            return Err(LindError::Other(Errno::EINVAL));
        }
        if !cage::registered_runtime(RUNTIME_TYPE_LFI)
            .is_some_and(|runtime| std::ptr::addr_eq(runtime, self as &dyn LindRuntime))
        {
            return Err(LindError::Other(Errno::ENODEV));
        }
        let _lifecycle = self.lifecycle.lock().unwrap();

        //we assume that the cage is alive and has been properly initialized before creating a thread
        // let core = cage::get_cage(cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        // if core.is_dead.load(Ordering::Acquire) {
        //     return Err(LindError::Other(Errno::ESRCH));
        // }

        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let mut cage = state.lock().unwrap();
        if !cage.initialized {
            return Err(LindError::Other(Errno::EINVAL));
        }
        if cage.main_thread.is_some() || !cage.threads.is_empty() {
            return Err(LindError::Other(Errno::EBUSY));
        }
        let prepared = unsafe { lfi_ctx_new(cage.sandbox.as_ptr(), std::ptr::null_mut()) };
        let Some(prepared) = NonNull::new(prepared) else {
            return Err(library_error("lfi_ctx_new", Errno::ENOMEM));
        };
        unsafe { (*lfi_ctx_regs(prepared.as_ptr())).rsp = cage.stack_pointer as u64 };
        let thread = LindLfiThread::new(prepared, cage.first_thread_entry, None);
        cage.main_thread = Some(thread_id);
        cage.threads.insert(thread_id, thread.clone());
        if let Err(error) =
            spawn_thread_worker(state.clone(), thread, cage_id, thread_id, true, None)
        {
            eprintln!("[lind-lfi] cannot spawn cage {cage_id} thread {thread_id}: {error}");
            cage.threads.remove(&thread_id);
            cage.main_thread = None;
            return Err(LindError::Other(Errno::EAGAIN));
        }
        Ok(())
    }

    fn terminate_thread(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        status: i32,
    ) -> LindResult<()> {
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        let thread = cage
            .threads
            .get(&thread_id)
            .ok_or(LindError::Other(Errno::ESRCH))?;
        if !thread.running.load(Ordering::Acquire) {
            return Err(LindError::Other(Errno::ESRCH));
        }
        thread
            .requested_exit_status
            .lock()
            .unwrap()
            .get_or_insert(status);
        Ok(())
    }

    fn terminate_cage(&self, cage_id: CageId) -> LindResult<()> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        if cage
            .threads
            .values()
            .any(|thread| thread.running.load(Ordering::Acquire))
        {
            return Err(LindError::Other(Errno::EBUSY));
        }
        drop(cage);
        self.cages.remove(cage_id);
        threei::remove_cage_runtime(cage_id);
        Ok(())
    }

    fn apply_staging_cage(&self, _staging_id: CageId, _target_id: CageId) -> LindResult<()> {
        unsupported()
    }
    fn duplicate_cage(&self, _cage_id: CageId, _new_id: CageId) -> LindResult<()> {
        unsupported()
    }
    fn duplicate_thread(
        &self,
        source_cage_id: CageId,
        source_thread_id: ThreadId,
        destination_cage_id: CageId,
        new_thread_id: ThreadId,
        args: &LindThreadDuplicateArgs,
    ) -> LindResult<()> {
        if args.mode != ThreadDuplicateMode::PthreadClone {
            return unsupported();
        }
        if source_cage_id != destination_cage_id
            || source_thread_id > i32::MAX as u32
            || new_thread_id > i32::MAX as u32
            || args.parent_result != new_thread_id as i64
            || args.child_result != 0
        {
            return Err(LindError::Other(Errno::EINVAL));
        }
        if !cage::registered_runtime(RUNTIME_TYPE_LFI)
            .is_some_and(|runtime| std::ptr::addr_eq(runtime, self as &dyn LindRuntime))
        {
            return Err(LindError::Other(Errno::ENODEV));
        }
        let active_thread = ACTIVE.with(|active| {
            active
                .borrow()
                .as_ref()
                .filter(|active| {
                    active.cage_id == source_cage_id && active.thread_id == source_thread_id
                })
                .map(|active| active.thread.clone())
        });
        let active_thread = active_thread.ok_or(LindError::Other(Errno::ESRCH))?;
        let _lifecycle = self.lifecycle.lock().unwrap();
        let core = cage::get_cage(source_cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        if core.is_dead.load(Ordering::Acquire) {
            return Err(LindError::Other(Errno::ESRCH));
        }
        let state = self
            .cages
            .get(source_cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let mut cage = state.lock().unwrap();
        if !cage
            .threads
            .get(&source_thread_id)
            .is_some_and(|thread| Arc::ptr_eq(thread, &active_thread))
            || cage.threads.contains_key(&new_thread_id)
        {
            return Err(LindError::Other(Errno::ESRCH));
        }
        if args.clone_args.cage_id != source_cage_id {
            return Err(LindError::Other(Errno::EFAULT));
        }

        let sandbox = cage.sandbox.as_ptr();
        let clone_arg_address = usize::try_from(args.clone_args.address)
            .map_err(|_| LindError::Other(Errno::EFAULT))?;
        let clone_arg_address = unsafe {
            if range_has_protection(
                sandbox,
                clone_arg_address,
                size_of::<CloneArgStruct>(),
                LFI_PROT_READ,
            ) {
                clone_arg_address
            } else {
                lfi_box_p2l(sandbox, clone_arg_address)
            }
        };
        if !range_has_protection(
            sandbox,
            clone_arg_address,
            size_of::<CloneArgStruct>(),
            LFI_PROT_READ,
        ) {
            eprintln!("[lind-lfi] invalid clone argument memory at {clone_arg_address:#x}");
            return Err(LindError::Other(Errno::EFAULT));
        }
        let mut clone_args = CloneArgStruct::default();
        unsafe {
            lfi_box_copyfm(
                sandbox,
                (&mut clone_args as *mut CloneArgStruct).cast(),
                clone_arg_address,
                size_of::<CloneArgStruct>(),
            );
        }
        let required =
            sysdefs::constants::sys_const::CLONE_VM | sysdefs::constants::sys_const::CLONE_THREAD;
        if clone_args.flags & required != required || clone_args.stack_size == 0 {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let stack =
            usize::try_from(clone_args.stack).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let stack_size =
            usize::try_from(clone_args.stack_size).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let stack_start = stack
            .checked_sub(stack_size)
            .ok_or(LindError::Other(Errno::EFAULT))?;
        if !range_has_protection(
            sandbox,
            stack_start,
            stack_size,
            LFI_PROT_READ | LFI_PROT_WRITE,
        ) {
            eprintln!("[lind-lfi] invalid clone stack at {stack_start:#x}+{stack_size:#x}");
            return Err(LindError::Other(Errno::EFAULT));
        }
        let set_tls = clone_args.flags & sysdefs::constants::sys_const::CLONE_SETTLS != 0;
        if set_tls
            && clone_args.tls != 0
            && !range_has_protection(
                sandbox,
                usize::try_from(clone_args.tls).map_err(|_| LindError::Other(Errno::EFAULT))?,
                1,
                LFI_PROT_READ,
            )
        {
            return Err(LindError::Other(Errno::EFAULT));
        }

        let parent_ctx =
            NonNull::new(unsafe { lfi_cur_ctx() }).ok_or(LindError::Other(Errno::ESRCH))?;
        let parent_regs = unsafe { *lfi_ctx_regs(parent_ctx.as_ptr()) };
        let entry =
            usize::try_from(parent_regs.r11).map_err(|_| LindError::Other(Errno::EFAULT))?;
        if !range_has_protection(sandbox, entry, 1, LFI_PROT_EXEC) {
            eprintln!("[lind-lfi] invalid clone continuation at {entry:#x}");
            return Err(LindError::Other(Errno::EFAULT));
        }
        let child_ctx = NonNull::new(unsafe { lfi_ctx_new(sandbox, std::ptr::null_mut()) })
            .ok_or_else(|| library_error("lfi_ctx_new", Errno::ENOMEM))?;
        unsafe {
            *lfi_ctx_regs(child_ctx.as_ptr()) = parent_regs;
            lfi_ctx_regs_relink_ctxreg(child_ctx.as_ptr());
            (*lfi_ctx_regs(child_ctx.as_ptr())).rax = 0;
            (*lfi_ctx_regs(child_ctx.as_ptr())).rsp = stack as u64;
            let tls = if set_tls {
                clone_args.tls
            } else {
                lfi_ctx_get_tp(parent_ctx.as_ptr())
            };
            lfi_ctx_set_tp(child_ctx.as_ptr(), tls);
        }

        let clear_child_tid =
            (clone_args.flags & sysdefs::constants::sys_const::CLONE_CHILD_CLEARTID != 0)
                .then_some(clone_args.child_tid);
        let thread = LindLfiThread::new(child_ctx, entry, clear_child_tid);
        cage.threads.insert(new_thread_id, thread.clone());
        let start_gate = Arc::new(Barrier::new(2));
        if let Err(error) = spawn_thread_worker(
            state.clone(),
            thread,
            source_cage_id,
            new_thread_id,
            false,
            Some(start_gate.clone()),
        ) {
            cage.threads.remove(&new_thread_id);
            eprintln!(
                "[lind-lfi] cannot spawn cage {source_cage_id} thread {new_thread_id}: {error}"
            );
            return Err(LindError::Other(Errno::EAGAIN));
        }

        let tid = (new_thread_id as i32).to_ne_bytes();
        for address in [args.set_parent_tid, args.set_child_tid]
            .into_iter()
            .flatten()
        {
            unsafe {
                lfi_box_copyto_checked(
                    sandbox,
                    address as usize,
                    tid.as_ptr().cast(),
                    size_of_val(&tid),
                );
            }
        }
        start_gate.wait();
        Ok(())
    }
    fn notify_signal(&self, _cage_id: CageId, _thread: ThreadId) -> LindResult<()> {
        unsupported()
    }
    fn run_handler(&self, _cage_id: CageId, _call: &LindHandlerCall) -> LindResult<HandlerReturn> {
        unsupported()
    }
    fn do_mmap(
        &self,
        cage_id: CageId,
        args: &LindMmapArgs,
        reservation: bool,
    ) -> LindResult<HostAddress> {
        if reservation {
            crate::memory::validate_reservation(args, self.reservation_size()?)?;
            let _lifecycle = self.lifecycle.lock().unwrap();
            if self.cages.get(cage_id).is_some() {
                return Err(LindError::Other(Errno::EBUSY));
            }
            let pagesize = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if pagesize <= 0 {
                eprintln!("[lind-lfi] failed to query host page size");
                return Err(LindError::Other(Errno::EIO));
            }
            unsafe {
                let core = NonNull::new(lfi_new(
                    LFIOptions {
                        pagesize: pagesize as usize,
                        boxsize: args.length as usize,
                        ..Default::default()
                    },
                    1,
                ))
                .ok_or_else(|| library_error("lfi_new", Errno::ENOMEM))?;
                let sandbox = match NonNull::new(lfi_box_new(core.as_ptr())) {
                    Some(sandbox) => sandbox,
                    None => {
                        let error = library_error("lfi_box_new", Errno::ENOMEM);
                        lfi_free(core.as_ptr());
                        return Err(error);
                    }
                };
                lfi_sys_handler(core.as_ptr(), Some(syscall_handler));
                let base = lfi_box_info(sandbox.as_ptr()).base;
                self.cages.insert(
                    cage_id,
                    Mutex::new(LindLfiCage {
                        core,
                        sandbox,
                        first_thread_entry: 0,
                        stack_pointer: 0,
                        initialized: false,
                        main_thread: None,
                        threads: HashMap::new(),
                        manager: self.manager.get().cloned(),
                    }),
                );
                return Ok(base as u64);
            }
        }
        if args.prot & !(libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC) != 0 {
            return Err(LindError::Other(Errno::EINVAL));
        }
        if args.flags & libc::MAP_SHARED != 0 {
            return Err(LindError::Other(Errno::ENOSYS));
        }
        // A failed executable MAP_FIXED verification can destroy the mapping
        // it replaces. Require a separate verified mprotect instead.
        if args.prot & libc::PROT_EXEC != 0 {
            return Err(LindError::Other(Errno::EACCES));
        }
        let address = usize::try_from(args.address).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let length = usize::try_from(args.length).map_err(|_| LindError::Other(Errno::EINVAL))?;
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        let sandbox = cage.sandbox.as_ptr();
        let info = unsafe { lfi_box_info(sandbox) };
        // LFI has already installed these guard pages as part of the sandbox.
        if args.flags & MAP_RUNTIME as i32 != 0
            && args.prot == libc::PROT_NONE
            && ((address == info.base && length == info.min - info.base)
                || (address == info.max && length == info.base + info.size - info.max))
        {
            return Ok(address as u64);
        }
        let logical = unsafe { lfi_box_p2l(sandbox, address) };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return Err(LindError::Other(Errno::EIO));
        }
        let page_size = page_size as usize;
        if length == 0
            || !address.is_multiple_of(page_size)
            || !length.is_multiple_of(page_size)
            || !unsafe { lfi_box_bufvalid(sandbox, logical, length) }
        {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let mut replacing = false;
        for offset in (0..length).step_by(page_size) {
            let mut info = LFIMapInfo::default();
            if unsafe { lfi_box_mquery(sandbox, logical + offset, &mut info) } {
                replacing = true;
                break;
            }
        }
        let flags = LFI_MAP_PRIVATE
            | if args.flags & libc::MAP_ANONYMOUS != 0 {
                LFI_MAP_ANONYMOUS
            } else {
                0
            };
        let mapped = unsafe {
            lfi_box_mapat_unpinned(
                sandbox,
                logical,
                length,
                args.prot,
                flags,
                args.fd,
                args.offset,
            )
        };
        if mapped == usize::MAX {
            if replacing {
                eprintln!(
                    "[lind-lfi] warning: failed fixed mapping replacement may have discarded \
                     the old mapping; RawPOSIX's vmmap may be inconsistent"
                );
            }
            return Err(library_error("lfi_box_mapat_unpinned", Errno::ENOMEM));
        }
        Ok(unsafe { lfi_box_l2p(sandbox, mapped) } as u64)
    }
    fn do_mprotect(&self, cage_id: CageId, args: &LindMprotectArgs) -> LindResult<()> {
        let address = usize::try_from(args.address).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let length = usize::try_from(args.length).map_err(|_| LindError::Other(Errno::EINVAL))?;
        if length == 0 {
            return Ok(());
        }
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        let sandbox = cage.sandbox.as_ptr();
        let logical = unsafe { lfi_box_p2l(sandbox, address) };
        let mut old_protections = Vec::new();
        if args.prot & libc::PROT_EXEC != 0 {
            if args.prot & libc::PROT_WRITE != 0 {
                return Err(LindError::Other(Errno::EACCES));
            }
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if page_size <= 0 {
                return Err(LindError::Other(Errno::EIO));
            }
            let page_size = page_size as usize;
            if !address.is_multiple_of(page_size) || !length.is_multiple_of(page_size) {
                return Err(LindError::Other(Errno::EINVAL));
            }
            for offset in (0..length).step_by(page_size) {
                let page = logical
                    .checked_add(offset)
                    .ok_or(LindError::Other(Errno::EFAULT))?;
                let mut info = LFIMapInfo::default();
                if !unsafe { lfi_box_mquery(sandbox, page, &mut info) }
                    || info.flags & LFI_MAP_ANONYMOUS == 0
                    || info.flags & (LFI_MAP_SHARED | LFI_MAP_RESERVE | LFI_MAP_PINNED) != 0
                {
                    return Err(LindError::Other(Errno::EACCES));
                }
                old_protections.push(info.prot);
            }
        }
        let result = unsafe { lfi_box_mprotect_mapped(sandbox, logical, length, args.prot) };
        if result != 0 {
            eprintln!("[lind-lfi] lfi_box_mprotect_mapped failed: {result}");
            // LFI makes pages read-only before verification but does not restore
            // their original protections if verification fails.
            if !old_protections.is_empty() {
                let page_size = length / old_protections.len();
                for (index, prot) in old_protections.into_iter().enumerate() {
                    if unsafe {
                        libc::mprotect((address + index * page_size) as *mut _, page_size, prot)
                    } != 0
                    {
                        eprintln!(
                            "[lind-lfi] failed to restore page protection: {}",
                            std::io::Error::last_os_error()
                        );
                        std::process::abort();
                    }
                }
            }
            let errno = result
                .checked_neg()
                .and_then(|code| Errno::from_discriminant(code).ok())
                .unwrap_or(Errno::EIO);
            return Err(LindError::Other(errno));
        }
        Ok(())
    }
    fn do_munmap(&self, cage_id: CageId, args: &LindMunmapArgs) -> LindResult<()> {
        let address = usize::try_from(args.address).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let length = usize::try_from(args.length).map_err(|_| LindError::Other(Errno::EINVAL))?;
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        let sandbox = cage.sandbox.as_ptr();
        let logical = unsafe { lfi_box_p2l(sandbox, address) };
        let result = unsafe { lfi_box_munmap_unpinned(sandbox, logical, length) };
        if result != 0 {
            eprintln!("[lind-lfi] lfi_box_munmap_unpinned failed: {result}");
            return Err(LindError::Other(Errno::EINVAL));
        }
        Ok(())
    }
}
