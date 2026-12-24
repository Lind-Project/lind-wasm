//! Initial-image LFI implementation of Lind-IF and syscall dispatch to 3i.
//!
//! LFI owns its reservation; guest mappings are coordinated through 3i.
//! Same-cage pthread clones run in independent host workers with copied LFI
//! contexts. Fork captures the calling thread at a syscall boundary.
//! Staging/exec remain unsupported. Grate handlers run on the calling host
//! thread in pooled contexts and return through the guest's `_lfi_ret`.
//! Termination is cooperative at syscall boundaries.

use super::*;
#[path = "bootstrap.rs"]
mod bootstrap;
#[path = "signal.rs"]
mod signal;
use crate::cage_table::CageTable;
use crate::unsupported;
use ::lind_if::{
    AbiDescriptor, CageId, Errno, GuestAddress, HandlerReturn, HostAddress, LindArgVec,
    LindCloneArgs, LindDuplicateMappingArgs, LindError, LindHandlerCall, LindInitArgs, LindMmapArgs,
    LindMprotectArgs, LindMunmapArgs, LindResult, LindRuntime, LindThreadDuplicateArgs,
    ThreadDuplicateMode, ThreadId, VmmapCopier,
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
    engine: OnceLock<Arc<LfiEngine>>,
}

impl LfiRuntime {
    pub const fn new() -> Self {
        Self {
            cages: CageTable::new(),
            lifecycle: Mutex::new(()),
            manager: OnceLock::new(),
            engine: OnceLock::new(),
        }
    }

    /// Register the runtime and Core's retirement service before any worker runs.
    pub fn register(&'static self) {
        cage::register_runtime(RUNTIME_TYPE_LFI, self);
        threei::register_trampoline(RUNTIME_TYPE_LFI, grate_callback_trampoline, 0);
        ::lind_if::register_core(&cage::CORE);
    }

    fn duplicate_fork_thread(
        &self,
        source_id: CageId,
        source_thread_id: ThreadId,
        child_id: CageId,
        child_thread_id: ThreadId,
        args: &LindThreadDuplicateArgs,
    ) -> LindResult<()> {
        if source_id == child_id
            || child_thread_id != cage::MAIN_THREAD_ID as ThreadId
            || args.clone_args.cage_id != source_id
            || args.parent_result != child_id as i64
            || args.child_result != 0
        {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let active = ACTIVE.with(|active| {
            active.borrow().as_ref()
                .filter(|active| active.cage_id == source_id && active.thread_id == source_thread_id)
                .map(|active| active.thread.clone())
        }).ok_or(LindError::Other(Errno::ESRCH))?;
        if !active.signal_frames.lock().unwrap().is_empty() {
            return Err(LindError::Other(Errno::ENOSYS));
        }
        let _lifecycle = self.lifecycle.lock().unwrap();
        let source = self.cages.get(source_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let destination = self.cages.get(child_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let parent = source.lock().unwrap();
        let mut child = destination.lock().unwrap();
        if !parent.threads.get(&source_thread_id).is_some_and(|thread| Arc::ptr_eq(thread, &active))
            || !child.threads.is_empty()
            || active.pending_fork.lock().unwrap().is_some()
        {
            return Err(LindError::Other(Errno::EBUSY));
        }
        let parent_box = parent.sandbox.as_ptr();
        let child_box = child.sandbox.as_ptr();
        child.handler_return = parent.handler_return.map(|address| {
            let address = child.guest_base + (address - parent.guest_base);
            unsafe { lfi_box_register_ret(child_box, address) };
            address
        });
        let clone_address = sandbox_address(parent_box, args.clone_args.address);
        let mut clone_args = CloneArgStruct::default();
        if !unsafe {
            lfi_box_copyfm_checked(parent_box, (&mut clone_args as *mut CloneArgStruct).cast(),
                clone_address, size_of::<CloneArgStruct>())
        } {
            return Err(LindError::Other(Errno::EFAULT));
        }
        if let Some((address, saved)) = active.clone_scratch.lock().unwrap().as_ref() {
            let address = sandbox_address(child_box, *address as u64);
            if !unsafe {
                lfi_box_copyto_checked(child_box, address, saved.as_ptr().cast(), saved.len())
            } {
                return Err(LindError::Other(Errno::EFAULT));
            }
        }
        if clone_args.flags & (sysdefs::constants::sys_const::CLONE_VM
            | sysdefs::constants::sys_const::CLONE_THREAD) != 0
            || clone_args.stack != 0 || clone_args.stack_size != 0
            || clone_args.flags & sysdefs::constants::sys_const::CLONE_SETTLS != 0
        {
            return Err(LindError::Other(Errno::ENOSYS));
        }
        let parent_tid = args.set_parent_tid.map(|address| sandbox_address(parent_box, address));
        let child_tid = args.set_child_tid.map(|address| sandbox_address(child_box, address));
        for (sandbox, address) in [(parent_box, parent_tid), (child_box, child_tid)] {
            if let Some(address) = address {
                if !range_has_protection(sandbox, address, size_of::<i32>(), LFI_PROT_WRITE) {
                    return Err(LindError::Other(Errno::EFAULT));
                }
            }
        }
        let context = unsafe { lfi_cur_ctx() };
        if context.is_null() || unsafe { lfi_ctx_box(context) } != parent_box {
            return Err(LindError::Other(Errno::ESRCH));
        }
        let child_context = NonNull::new(unsafe { lfi_ctx_duplicate(context, child_box) })
            .ok_or_else(|| library_error("lfi_ctx_duplicate", Errno::ENOMEM))?;
        unsafe { (*lfi_ctx_regs(child_context.as_ptr())).rax = args.child_result as u64 };
        let clear_child_tid =
            (clone_args.flags & sysdefs::constants::sys_const::CLONE_CHILD_CLEARTID != 0)
                .then_some(clone_args.child_tid);
        let thread = LindLfiThread::forked(child_context, clear_child_tid);
        child.main_thread = Some(child_thread_id);
        child.threads.insert(child_thread_id, thread.clone());
        let gate = Arc::new(Barrier::new(2));
        if let Err(error) = spawn_thread_worker(
            destination.clone(), thread, child_id, child_thread_id, true, Some(gate.clone()),
        ) {
            child.threads.remove(&child_thread_id);
            child.main_thread = None;
            eprintln!("[lind-lfi] cannot spawn fork child {child_id}: {error}");
            return Err(LindError::Other(Errno::EAGAIN));
        }
        if let Some(manager) = &child.manager {
            manager.increment();
        }
        let tid = (child_id as i32).to_ne_bytes();
        for (sandbox, address) in [(parent_box, parent_tid), (child_box, child_tid)] {
            if let Some(address) = address {
                if !unsafe { lfi_box_copyto_checked(sandbox, address, tid.as_ptr().cast(), tid.len()) } {
                    eprintln!("[lind-lfi] fork TID address became inaccessible");
                }
            }
        }
        *active.pending_fork.lock().unwrap() = Some((child_id, gate));
        Ok(())
    }
}

impl Default for LfiRuntime {
    fn default() -> Self {
        Self::new()
    }
}

struct LfiEngine(NonNull<LFIEngine>);

// LFI serializes engine box reservations internally. The handler is installed
// before the engine is shared and never changed afterwards.
unsafe impl Send for LfiEngine {}
unsafe impl Sync for LfiEngine {}

impl Drop for LfiEngine {
    fn drop(&mut self) {
        unsafe { lfi_free(self.0.as_ptr()) }
    }
}

struct LindLfiCage {
    engine: Arc<LfiEngine>,
    sandbox: NonNull<LFIBox>,
    guest_base: usize,
    first_thread_entry: usize,
    stack_pointer: usize,
    initialized: bool,
    main_thread: Option<ThreadId>, //FIXME: Is this really needed?
    threads: HashMap<ThreadId, Arc<LindLfiThread>>,
    manager: Option<Arc<::lind_if::LindCageManager>>,
    reports_exit_status: bool,
    /// Guest `_lfi_ret`, registered with LFI as the grate-handler return address.
    handler_return: Option<usize>,
    /// Idle contexts for grate-handler invocations, each with its own sandbox stack.
    handler_contexts: Vec<HandlerContext>,
}

/// An LFI context reserved for running one grate handler at a time.
struct HandlerContext {
    context: NonNull<LFIContext>,
    stack_top: usize,
}

const HANDLER_STACK_SIZE: usize = 512 * 1024;

// After insertion, native handles are accessed under the cage mutex. Drop runs
// only after the table and all worker references release the cage.
unsafe impl Send for LindLfiCage {}

impl Drop for LindLfiCage {
    fn drop(&mut self) {
        unsafe {
            for handler in self.handler_contexts.drain(..) {
                lfi_ctx_free(handler.context.as_ptr());
            }
            lfi_box_free(self.sandbox.as_ptr());
        }
    }
}

struct LindLfiThread {
    context: AtomicPtr<LFIContext>,
    entry: usize,
    running: AtomicBool,
    requested_exit_status: Mutex<Option<i32>>,
    epoch: Arc<AtomicU64>,
    signal_frames: Mutex<Vec<signal::SignalFrame>>,
    clear_child_tid: AtomicU64,
    resume: bool,
    pending_fork: Mutex<Option<(CageId, Arc<Barrier>)>>,
    clone_scratch: Mutex<Option<(usize, [u8; size_of::<CloneArgStruct>()])>>,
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
            epoch: Arc::new(AtomicU64::new(0)),
            signal_frames: Mutex::new(Vec::new()),
            clear_child_tid: AtomicU64::new(clear_child_tid.unwrap_or(0)),
            resume: false,
            pending_fork: Mutex::new(None),
            clone_scratch: Mutex::new(None),
        })
    }

    fn forked(context: NonNull<LFIContext>, clear_child_tid: Option<GuestAddress>) -> Arc<Self> {
        Arc::new(Self {
            context: AtomicPtr::new(context.as_ptr()),
            entry: 0,
            running: AtomicBool::new(true),
            requested_exit_status: Mutex::new(None),
            epoch: Arc::new(AtomicU64::new(0)),
            signal_frames: Mutex::new(Vec::new()),
            clear_child_tid: AtomicU64::new(clear_child_tid.unwrap_or(0)),
            resume: true,
            pending_fork: Mutex::new(None),
            clone_scratch: Mutex::new(None),
        })
    }

    fn run(&self) -> i32 {
        // Only the owning worker runs or releases this context. Other threads
        // share the control state, and Drop cannot run while the worker holds an Arc.
        let context = NonNull::new(self.context.load(Ordering::Acquire))
            .expect("LFI thread context already consumed");
        unsafe {
            if self.resume {
                let mut status = 0;
                if lfi_ctx_resume(context.as_ptr(), &mut status) {
                    status
                } else {
                    library_error("lfi_ctx_resume", Errno::EIO);
                    127
                }
            } else {
                lfi_ctx_run(context.as_ptr(), self.entry)
            }
        }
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

fn sandbox_address(sandbox: *mut LFIBox, address: u64) -> usize {
    if address == 0 {
        0
    } else {
        (unsafe { lfi_box_info(sandbox).base }) + (address as usize & u32::MAX as usize)
    }
}

enum SyscallOutcome {
    Return(i64),
    SignalReturn,
    Exit(i32),
}

/// Offset of the guest's exported `_lfi_ret` (the upstream library-sandbox
/// convention). Grate handlers return to it through LFI's `ret` runtime call.
fn handler_return_symbol(elf: &goblin::elf::Elf) -> Option<usize> {
    elf.syms
        .iter()
        .map(|symbol| (symbol, elf.strtab.get_at(symbol.st_name)))
        .chain(elf.dynsyms.iter().map(|symbol| (symbol, elf.dynstrtab.get_at(symbol.st_name))))
        .find(|(symbol, name)| {
            *name == Some("_lfi_ret") && symbol.is_function() && symbol.st_value != 0
        })
        .and_then(|(symbol, _)| usize::try_from(symbol.st_value).ok())
}

thread_local! {
    /// Grate-handler invocations active on this host thread, innermost last.
    static HANDLER_FRAMES: RefCell<Vec<(CageId, *mut LFIContext)>> =
        const { RefCell::new(Vec::new()) };
}

/// Forward an LFI guest syscall to 3i on behalf of `cage_id`.
///
/// Lind's own calls carry 3i argument cage IDs that do not fit the Linux
/// six-register ABI. LFI guests issue `REGISTER_HANDLER_SYSCALL` with
/// glibc's `register_handler(targetcage, targetcallnum, handlefunccage,
/// handler)` argument order.
fn forward_syscall(cage_id: CageId, number: u64, args: [u64; 6]) -> i64 {
    let id = cage_id;
    if number == threei::threei_const::REGISTER_HANDLER_SYSCALL {
        return threei::make_syscall(
            id, number, 0, id, args[0], args[1], UNUSED_ARG, args[2], args[3], UNUSED_ID,
            UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID, UNUSED_ARG, UNUSED_ID,
        );
    }
    threei::make_syscall(
        id, number, 0, id, args[0], id, args[1], id, args[2], id, args[3], id, args[4], id,
        args[5], id,
    )
}

/// Syscalls made by a grate handler belong to the grate cage. Operations that
/// would replace or retire the borrowed host thread are rejected.
fn handler_syscall(cage_id: CageId, ctx: *mut LFIContext) -> i64 {
    let (number, args) = unsafe {
        let regs = &*lfi_ctx_regs(ctx);
        (regs.rax, [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9])
    };
    if matches!(
        number as i64,
        libc::SYS_rt_sigreturn
            | libc::SYS_fork
            | libc::SYS_vfork
            | libc::SYS_clone
            | libc::SYS_clone3
            | libc::SYS_execve
            | libc::SYS_execveat
            | libc::SYS_exit
            | libc::SYS_exit_group
    ) {
        return -(libc::ENOSYS as i64);
    }
    forward_syscall(cage_id, number, args)
}

/// Run a grate handler inside the grate's box on the calling host thread.
fn invoke_handler(
    state: &Mutex<LindLfiCage>,
    cage_id: CageId,
    call: &LindHandlerCall,
) -> LindResult<HandlerReturn> {
    let (sandbox, thread_pointer, pooled) = {
        let mut cage = state.lock().unwrap();
        if cage.handler_return.is_none() {
            eprintln!("[lind-lfi] grate {cage_id} does not export _lfi_ret");
            return Err(LindError::Other(Errno::ENOSYS));
        }
        // Handlers share the grate main thread's TLS.
        let thread_pointer = cage
            .main_thread
            .and_then(|thread| cage.threads.get(&thread))
            .map(|thread| thread.context.load(Ordering::Acquire))
            .filter(|context| !context.is_null())
            .map(|context| unsafe { lfi_ctx_get_tp(context) });
        (cage.sandbox.as_ptr(), thread_pointer, cage.handler_contexts.pop())
    };
    let handler = match pooled {
        Some(handler) => handler,
        None => {
            let stack = bootstrap::map(cage_id, 0, HANDLER_STACK_SIZE, false)?;
            let Some(context) = NonNull::new(unsafe { lfi_ctx_new(sandbox, std::ptr::null_mut()) })
            else {
                return Err(library_error("lfi_ctx_new", Errno::ENOMEM));
            };
            HandlerContext { context, stack_top: stack + HANDLER_STACK_SIZE }
        }
    };
    let [a, b, c, d, e, f] = call.args;
    // SysV passes the trailing seven arguments above the return address.
    let stack_args = [
        c.owner_cage_id, d.value, d.owner_cage_id, e.value, e.owner_cage_id, f.value,
        f.owner_cage_id,
    ];
    let stack_pointer = (handler.stack_top - 128) & !15;
    let copied = unsafe {
        lfi_box_copyto_checked(
            sandbox,
            stack_pointer,
            stack_args.as_ptr().cast(),
            size_of_val(&stack_args),
        )
    };
    let mut context = handler.context.as_ptr();
    let result = if copied {
        unsafe {
            (*lfi_ctx_regs(context)).rsp = stack_pointer as u64;
            if let Some(thread_pointer) = thread_pointer {
                lfi_ctx_set_tp(context, thread_pointer);
            }
        }
        let register_args = [cage_id, a.value, a.owner_cage_id, b.value, b.owner_cage_id, c.value];
        HANDLER_FRAMES.with(|frames| frames.borrow_mut().push((cage_id, context)));
        let result = unsafe {
            lind_lfi_invoke6(sandbox, &mut context, call.handler as usize, register_args.as_ptr())
        };
        HANDLER_FRAMES.with(|frames| frames.borrow_mut().pop());
        Ok(result)
    } else {
        Err(LindError::Other(Errno::EFAULT))
    };
    state.lock().unwrap().handler_contexts.push(handler);
    result
}

/// 3i's grate trampoline for `RUNTIME_TYPE_LFI`.
extern "C" fn grate_callback_trampoline(
    handler: u64,
    cage_id: u64,
    arg1: u64,
    arg1_cage: u64,
    arg2: u64,
    arg2_cage: u64,
    arg3: u64,
    arg3_cage: u64,
    arg4: u64,
    arg4_cage: u64,
    arg5: u64,
    arg5_cage: u64,
    arg6: u64,
    arg6_cage: u64,
) -> i64 {
    let call = LindHandlerCall::from_3i(handler, [
        (arg1, arg1_cage),
        (arg2, arg2_cage),
        (arg3, arg3_cage),
        (arg4, arg4_cage),
        (arg5, arg5_cage),
        (arg6, arg6_cage),
    ]);
    let Some(runtime) = cage::registered_runtime(RUNTIME_TYPE_LFI) else {
        return threei::threei_const::GRATE_ERR;
    };
    runtime.run_handler(cage_id, &call).unwrap_or_else(|error| {
        eprintln!("[lind-lfi] grate call in cage {cage_id} failed: {error:?}");
        threei::threei_const::GRATE_ERR
    })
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
                    lfi_box_copyto_checked(lfi_ctx_box(ctx), sandbox_address(lfi_ctx_box(ctx), address),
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

fn thread_must_exit(active: &ActiveThread) -> bool {
    cage::thread_check_killed(active.cage_id, u64::from(active.thread_id))
        || cage::get_cage(active.cage_id)
            .is_some_and(|core| core.is_dead.load(Ordering::Acquire))
}

fn dispatch(ctx: *mut LFIContext) -> SyscallOutcome {
    ACTIVE.with(|active| {
        let active = active.borrow();
        let active = active.as_ref().expect("LFI syscall outside its worker");
        if let Some(status) = *active.thread.requested_exit_status.lock().unwrap() {
            return SyscallOutcome::Exit(status);
        }
        let (mut number, mut args, rsp) = unsafe {
            let regs = &*lfi_ctx_regs(ctx);
            (
                regs.rax,
                [regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9],
                regs.rsp,
            )
        };
        if thread_must_exit(active) {
            return SyscallOutcome::Exit(signal::exit_status(active.cage_id));
        }
        if number == libc::SYS_rt_sigreturn as u64 {
            return match signal::restore(ctx, active) {
                Ok(()) => SyscallOutcome::SignalReturn,
                Err(()) => SyscallOutcome::Exit(signal::fatal(
                    active.cage_id, active.thread_id, libc::SIGSEGV,
                )),
            };
        }
        if matches!(number as i64, libc::SYS_fork | libc::SYS_vfork | libc::SYS_clone | libc::SYS_clone3)
            && !active.thread.signal_frames.lock().unwrap().is_empty()
        {
            return SyscallOutcome::Return(-(libc::ENOSYS as i64));
        }
        if number == libc::SYS_rt_sigaction as u64 {
            args[4..].fill(UNUSED_ARG);
        } else if number == libc::SYS_rt_sigprocmask as u64 {
            if args[3] != size_of::<u64>() as u64 {
                return SyscallOutcome::Return(-(libc::EINVAL as i64));
            }
            args[3..].fill(UNUSED_ARG);
        }
        let native_fork = number == libc::SYS_fork as u64
            || number == libc::SYS_vfork as u64
            || (number == libc::SYS_clone as u64
                && args[0] & sysdefs::constants::sys_const::CLONE_VM == 0);
        if native_fork {
            let sandbox = unsafe { lfi_ctx_box(ctx) };
            let Some(scratch) = (rsp as usize)
                .checked_sub(128 + size_of::<CloneArgStruct>())
                .map(|address| address & !15)
            else {
                return SyscallOutcome::Return(-(libc::EFAULT as i64));
            };
            let mut clone_args = CloneArgStruct::default();
            if number == libc::SYS_clone as u64 {
                clone_args.flags = args[0] & !0xff;
                clone_args.exit_signal = args[0] & 0xff;
                clone_args.stack = args[1];
                clone_args.parent_tid = args[2];
                clone_args.child_tid = args[3];
                clone_args.tls = args[4];
            } else {
                clone_args.exit_signal = libc::SIGCHLD as u64;
                if number == libc::SYS_vfork as u64 {
                    clone_args.flags = sysdefs::constants::sys_const::CLONE_VFORK;
                }
            }
            let mut saved = [0; size_of::<CloneArgStruct>()];
            if !unsafe { lfi_box_copyfm_checked(sandbox, saved.as_mut_ptr().cast(), scratch, saved.len()) } {
                return SyscallOutcome::Return(-(libc::EFAULT as i64));
            }
            if !unsafe {
                lfi_box_copyto_checked(sandbox, scratch,
                    (&clone_args as *const CloneArgStruct).cast(), size_of::<CloneArgStruct>())
            } {
                if !unsafe { lfi_box_copyto_checked(sandbox, scratch, saved.as_ptr().cast(), saved.len()) } {
                    eprintln!("[lind-lfi] could not restore partially written native clone scratch");
                }
                return SyscallOutcome::Return(-(libc::EFAULT as i64));
            }
            *active.thread.clone_scratch.lock().unwrap() = Some((scratch, saved));
            number = sysdefs::constants::syscall_const::CLONE3_SYSCALL as u64;
            args = [scratch as u64, u64::from(active.thread_id), 0, 0, 0, 0];
        }
        // Core's exit handlers require a Lind thread ID as their second argument.
        if number == libc::SYS_exit as u64 || number == libc::SYS_exit_group as u64 {
            args[1] = u64::from(active.thread_id);
        }
        let id = active.cage_id;
        let result = forward_syscall(id, number, args);
        if let Some((address, saved)) = active.thread.clone_scratch.lock().unwrap().take() {
            if !unsafe { lfi_box_copyto_checked(lfi_ctx_box(ctx), address, saved.as_ptr().cast(), saved.len()) } {
                eprintln!("[lind-lfi] could not restore native clone syscall scratch");
            }
        }
        if let Some((child, gate)) = active.thread.pending_fork.lock().unwrap().take() {
            gate.wait();
            cage::vfork_wait(child);
        }
        if thread_must_exit(active) {
            return SyscallOutcome::Exit(signal::exit_status(active.cage_id));
        }
        match *active.thread.requested_exit_status.lock().unwrap() {
            Some(status) => SyscallOutcome::Exit(status),
            None => SyscallOutcome::Return(result),
        }
    })
}

unsafe extern "C" fn syscall_handler(ctx: *mut LFIContext) {
    let handler_cage = HANDLER_FRAMES.with(|frames| {
        frames.borrow().last().filter(|frame| frame.1 == ctx).map(|frame| frame.0)
    });
    if let Some(cage_id) = handler_cage {
        let result = handler_syscall(cage_id, ctx);
        unsafe { (*lfi_ctx_regs(ctx)).rax = result as u64 };
        return;
    }
    // All Rust locks, borrows and 3i frames are gone before lfi_ctx_exit
    // transfers control back to the worker without unwinding this frame.
    let outcome = dispatch(ctx);
    if let SyscallOutcome::Exit(status) = outcome {
        unsafe { lfi_ctx_exit(ctx, status) };
        return;
    }
    if let SyscallOutcome::Return(result) = outcome {
        unsafe { (*lfi_ctx_regs(ctx)).rax = result as u64 };
    }
    if let Some(status) = signal::deliver(ctx) {
        unsafe { lfi_ctx_exit(ctx, status) };
    }
}

fn run_thread(
    state: Arc<Mutex<LindLfiCage>>,
    thread: Arc<LindLfiThread>,
    cage_id: CageId,
    thread_id: ThreadId,
    is_main_thread: bool,
) {
    cage::lind_signal_init_native(
        cage_id,
        thread.epoch.clone(),
        thread_id as i32,
        is_main_thread,
        false,
    );
    cage::signal_epoch_refresh_thread(cage_id, u64::from(thread_id));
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
        None if cage::thread_check_killed(cage_id, u64::from(thread_id)) => {
            signal::exit_status(cage_id)
        }
        None => {
            cage::get_cage(cage_id)
                .expect("LFI cage disappeared before entry")
                .finish_initialization();
            thread.run()
        }
    };
    thread.release_context();
    signal::discard_frames(cage_id, thread_id, &thread);
    ACTIVE.with(|active| {
        let retired = active.borrow_mut().take().unwrap();
        assert_eq!(retired.thread_id, thread_id);
    });
    thread.running.store(false, Ordering::Release);
    let address = thread.clear_child_tid.load(Ordering::Acquire);
    if address != 0 {
        let cage = state.lock().unwrap();
        let sandbox = cage.sandbox.as_ptr();
        let local_address = sandbox_address(sandbox, address);
        let zero = 0i32;
        if unsafe {
            lfi_box_copyto_checked(
                sandbox,
                local_address,
                (&zero as *const i32).cast(),
                size_of_val(&zero),
            )
        } {
            let host_address = unsafe { lfi_box_l2p(sandbox, local_address) };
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
    let (manager, reports_exit_status) = {
        let mut cage = state.lock().unwrap();
        cage.threads.remove(&thread_id);
        (cage.manager.clone(), cage.reports_exit_status)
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
            if reports_exit_status {
                manager.cage_exited(exit_code);
            } else {
                manager.child_exited();
            }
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

    extern "C" fn mark_cage_dead(
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> i64 {
        cage::cage_record_exit_status(1892, cage::ExitStatus::Exited(37));
        cage::get_cage(1892)
            .unwrap()
            .is_dead
            .store(true, Ordering::Release);
        0
    }

    #[test]
    fn exiting_cage_stops_threads_at_syscall_boundaries() {
        const CAGE: u64 = 1892;
        const SYSCALL: u64 = 10023;
        cage::add_cage(
            CAGE,
            cage::Cage::new(CAGE, CAGE, "/".into(), RUNTIME_TYPE_LFI),
        );
        threei::set_cage_runtime(CAGE, RUNTIME_TYPE_LFI);
        assert_eq!(
            threei::register_handler(
                CAGE,
                CAGE,
                CAGE,
                SYSCALL,
                RUNTIME_TYPE_LFI,
                RAWPOSIX_CAGEID,
                mark_cage_dead as *const () as u64,
                0, 0, 0, 0, 0, 0, 0,
            ),
            0
        );
        unsafe {
            let engine = lfi_new(
                LFIOptions {
                    pagesize: libc::sysconf(libc::_SC_PAGESIZE) as usize,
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
            cage::lind_signal_init_native(CAGE, thread.epoch.clone(), 1, true, false);
            ACTIVE.with(|active| {
                *active.borrow_mut() = Some(ActiveThread {
                    cage_id: CAGE,
                    thread_id: 1,
                    thread: thread.clone(),
                });
            });
            (*lfi_ctx_regs(context.as_ptr())).rax = SYSCALL;
            assert!(matches!(
                dispatch(context.as_ptr()),
                SyscallOutcome::Exit(37)
            ));
            assert!(matches!(
                dispatch(context.as_ptr()),
                SyscallOutcome::Exit(37)
            ));
            ACTIVE.with(|active| *active.borrow_mut() = None);
            cage::lind_thread_exit(CAGE, 1);
            drop(thread);
            lfi_box_free(sandbox);
            lfi_free(engine);
        }
        threei::handler_table::_rm_cage_from_handler(CAGE);
        threei::remove_cage_runtime(CAGE);
        cage::remove_cage(CAGE);
    }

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

    fn belongs_to_runtime(&self, exe_path: &str) -> LindResult<bool> {
        // Static-PIE images named `*.lfi`.
        Ok(crate::image::has_lfi_extension(exe_path)
            && crate::image::classify(exe_path) == crate::image::ImageKind::ElfDyn)
    }

    fn get_host_address(&self, cage_id: CageId, address: GuestAddress) -> LindResult<HostAddress> {
        let state = self
            .cages
            .get(cage_id)
            .ok_or(LindError::Other(Errno::ENOENT))?;
        let cage = state.lock().unwrap();
        let address = usize::try_from(address).map_err(|_| LindError::Other(Errno::EFAULT))?;
        let sandbox = cage.sandbox.as_ptr();
        let address = unsafe { lfi_box_info(sandbox).base } + (address & u32::MAX as usize);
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
        Ok((cage.guest_base + (address - unsafe { lfi_box_info(sandbox).base })) as u64)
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

    fn syscall_pointer_translation(&self) -> Option<::lind_if::SyscallPointerTranslation> {
        Some(::lind_if::SyscallPointerTranslation::Low32Offset)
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
                    let handler_return = handler_return_symbol(&elf).and_then(|offset| {
                        (first_thread_entry - elf.entry as usize).checked_add(offset)
                    });
                    if let Some(address) = handler_return {
                        lfi_box_register_ret(sandbox, address);
                    }
                    let mut cage = state.lock().unwrap();
                    cage.first_thread_entry = first_thread_entry;
                    cage.stack_pointer = stack_pointer;
                    cage.handler_return = handler_return;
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

    fn apply_staging_cage(
        &self,
        _staging_id: CageId,
        _target_id: CageId,
        _commit: ::lind_if::ExecCommit,
    ) -> LindResult<()> {
        unsupported()
    }
    fn duplicate_cage(
        &self,
        cage_id: CageId,
        new_id: CageId,
        copier: Arc<dyn VmmapCopier>,
    ) -> LindResult<()> {
        // FIXME: Exclude host-side writes while LFI snapshots the source.
        if cage_id == new_id || new_id >= sysdefs::constants::lind_platform_const::MAX_CAGEID as u64 {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let active = ACTIVE.with(|active| {
            active.borrow().as_ref()
                .filter(|active| active.cage_id == cage_id)
                .map(|active| (active.thread_id, active.thread.clone()))
        }).ok_or(LindError::Other(Errno::ESRCH))?;
        if !active.1.signal_frames.lock().unwrap().is_empty() {
            return Err(LindError::Other(Errno::ENOSYS));
        }
        let _lifecycle = self.lifecycle.lock().unwrap();
        if threei::get_cage_runtime(new_id).is_some() {
            return Err(LindError::Other(Errno::EBUSY));
        }
        let state = self.cages.get(cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let destination = self.cages.get(new_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let parent = state.lock().unwrap();
        let child = destination.lock().unwrap();
        if !parent.threads.get(&active.0).is_some_and(|thread| Arc::ptr_eq(thread, &active.1))
            || child.initialized
            || !child.threads.is_empty()
            || !Arc::ptr_eq(&parent.engine, &child.engine)
        {
            return Err(LindError::Other(Errno::EBUSY));
        }
        let context = unsafe { lfi_cur_ctx() };
        if context.is_null() || unsafe { lfi_ctx_box(context) } != parent.sandbox.as_ptr() {
            return Err(LindError::Other(Errno::ESRCH));
        }
        unsafe {
            let sandbox = child.sandbox;
            let memfd = crate::memory::snapshot_mem_fd().map_err(|error| {
                eprintln!("[lind-lfi] cannot open process memory for fork: {error}");
                LindError::Other(Errno::EIO)
            })?;
            if !lfi_box_duplicate_state_into(parent.sandbox.as_ptr(), sandbox.as_ptr(), memfd) {
                return Err(library_error("lfi_box_duplicate_state_into", Errno::ENOMEM));
            }
        }
        let guest_base = parent.guest_base;
        let manager = parent.manager.clone();
        drop(child);
        drop(parent);
        copier.copy()?;
        let mut child = destination.lock().unwrap();
        child.guest_base = guest_base;
        child.initialized = true;
        child.manager = manager;
        child.reports_exit_status = false;
        threei::set_cage_runtime(new_id, RUNTIME_TYPE_LFI);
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
        // FIXME: LFI context duplication resumes a syscall return only; it
        // cannot capture an arbitrary asynchronously interrupted thread.
        if args.mode == ThreadDuplicateMode::SyscallFork {
            return self.duplicate_fork_thread(
                source_cage_id, source_thread_id, destination_cage_id, new_thread_id, args,
            );
        }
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
        if !active_thread.signal_frames.lock().unwrap().is_empty() {
            return Err(LindError::Other(Errno::ENOSYS));
        }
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
        let clone_arg_address = sandbox_address(sandbox, args.clone_args.address);
        let mut clone_args = CloneArgStruct::default();
        if !unsafe {
            lfi_box_copyfm_checked(
                sandbox,
                (&mut clone_args as *mut CloneArgStruct).cast(),
                clone_arg_address,
                size_of::<CloneArgStruct>(),
            )
        } {
            eprintln!("[lind-lfi] invalid clone argument memory at {clone_arg_address:#x}");
            return Err(LindError::Other(Errno::EFAULT));
        }
        let required =
            sysdefs::constants::sys_const::CLONE_VM | sysdefs::constants::sys_const::CLONE_THREAD;
        if clone_args.flags & required != required || clone_args.stack_size == 0 {
            return Err(LindError::Other(Errno::EINVAL));
        }
        let stack = sandbox_address(sandbox, clone_args.stack);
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
                sandbox_address(sandbox, clone_args.tls),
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
                sandbox_address(sandbox, clone_args.tls) as u64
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
                    sandbox_address(sandbox, address),
                    tid.as_ptr().cast(),
                    size_of_val(&tid),
                );
            }
        }
        start_gate.wait();
        Ok(())
    }
    fn notify_signal(&self, cage_id: CageId, thread: ThreadId) -> LindResult<()> {
        if self.cages.get(cage_id).is_none() {
            return Err(LindError::Other(Errno::ESRCH));
        }
        // The embedding process may not have installed a SIGUSR2 handler.
        // Core's epoch wakeup covers its condition-variable waits; other host
        // calls remain blocked until they return independently.
        cage::signal_epoch_refresh_thread(cage_id, u64::from(thread));
        Ok(())
    }
    fn run_handler(&self, cage_id: CageId, call: &LindHandlerCall) -> LindResult<HandlerReturn> {
        let state = self.cages.get(cage_id).ok_or(LindError::Other(Errno::ESRCH))?;
        invoke_handler(&state, cage_id, call)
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
                let engine = if let Some(engine) = self.engine.get() {
                    engine.clone()
                } else {
                    let core = NonNull::new(lfi_new(
                        LFIOptions {
                            pagesize: pagesize as usize,
                            boxsize: args.length as usize,
                            ..Default::default()
                        },
                        0,
                    ))
                    .ok_or_else(|| library_error("lfi_new", Errno::ENOMEM))?;
                    lfi_sys_handler(core.as_ptr(), Some(syscall_handler));
                    let engine = Arc::new(LfiEngine(core));
                    self.engine.set(engine.clone()).unwrap_or_else(|_| {
                        unreachable!("LFI lifecycle lock serializes engine initialization")
                    });
                    engine
                };
                let sandbox = NonNull::new(lfi_box_new(engine.0.as_ptr()))
                    .ok_or_else(|| library_error("lfi_box_new", Errno::ENOMEM))?;
                let base = lfi_box_info(sandbox.as_ptr()).base;
                self.cages.insert(
                    cage_id,
                    Mutex::new(LindLfiCage {
                        engine,
                        sandbox,
                        guest_base: base,
                        first_thread_entry: 0,
                        stack_pointer: 0,
                        initialized: false,
                        main_thread: None,
                        threads: HashMap::new(),
                        manager: self.manager.get().cloned(),
                        reports_exit_status: true,
                        handler_return: None,
                        handler_contexts: Vec::new(),
                    }),
                );
                return Ok(base as u64);
            }
        }
        if args.prot & !(libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC) != 0 {
            return Err(LindError::Other(Errno::EINVAL));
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
        let flags = if args.flags & libc::MAP_SHARED != 0 {
            LFI_MAP_SHARED
        } else {
            LFI_MAP_PRIVATE
        }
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

    fn do_duplicate_mapping(&self, args: &LindDuplicateMappingArgs) -> LindResult<()> {
        let source = self.cages.get(args.source_cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let destination = self.cages.get(args.destination_cage_id).ok_or(LindError::Other(Errno::ENOENT))?;
        let source = source.lock().unwrap();
        let destination = destination.lock().unwrap();
        let source_box = source.sandbox.as_ptr();
        let destination_box = destination.sandbox.as_ptr();
        let info = unsafe { lfi_box_info(source_box) };
        let child_info = unsafe { lfi_box_info(destination_box) };
        let address = usize::try_from(args.source_address).map_err(|_| LindError::Other(Errno::EINVAL))?;
        let length = usize::try_from(args.length).map_err(|_| LindError::Other(Errno::EINVAL))?;
        let offset = address.checked_sub(info.base).ok_or(LindError::Other(Errno::EINVAL))?;
        if child_info.base.checked_add(offset) != usize::try_from(args.destination_address).ok() {
            return Err(LindError::Other(Errno::EINVAL));
        }
        if args.flags & MAP_RUNTIME as i32 != 0
            && args.prot == libc::PROT_NONE
            && ((address == info.base && length == info.min - info.base)
                || (address == info.max && length == info.base + info.size - info.max))
        {
            return Ok(());
        }
        let logical = unsafe { lfi_box_p2l(source_box, address) };
        let memfd = crate::memory::snapshot_mem_fd().map_err(|error| {
            eprintln!("[lind-lfi] cannot open process memory for fork: {error}");
            LindError::Other(Errno::EIO)
        })?;
        if !unsafe { lfi_box_duplicate_mapping(source_box, destination_box, logical, length, memfd) } {
            return Err(library_error("lfi_box_duplicate_mapping", Errno::EIO));
        }
        Ok(())
    }
}
