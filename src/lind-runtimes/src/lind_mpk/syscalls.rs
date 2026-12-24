use crate::lind_mpk::RuntimeInfo::{
    InterposeHandlers, LIND_MPK_MAX_CONTEXTS, MPKSupervisorCtxStack, MpkCageThreadInfo,
    MpkThreadInfo, alias_context_stack, allocate_context_pages, context_stack_aliases,
    current_context_stack, current_ctx_stack, mpk_running_cage, privatize_context_stack_after_fork,
    set_interpose_handlers, MpkImage,
};
use crate::lind_mpk::execute::{CAGE_STACK_GUARD, current_tid, setup_supervisor_stack};
use crate::lind_mpk::gs_fork;
use crate::lind_mpk::signals::handle_signal;
use cage::{get_cage, init_vmmap, lind_signal_init_native};
use libc::{
    CLONE_CHILD_CLEARTID, CLONE_CHILD_SETTID, CLONE_CLEAR_SIGHAND, CLONE_DETACHED, CLONE_FILES,
    CLONE_FS, CLONE_INTO_CGROUP, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS,
    CLONE_NEWPID, CLONE_NEWUSER, CLONE_NEWUTS, CLONE_PARENT, CLONE_PARENT_SETTID, CLONE_PIDFD,
    CLONE_PTRACE, CLONE_SETTLS, CLONE_SIGHAND, CLONE_SYSVSEM, CLONE_THREAD, CLONE_UNTRACED,
    CLONE_VFORK, CLONE_VM, EINVAL, PIDFD_GET_TIME_NAMESPACE,
};
use std::arch::asm;
use std::env;
use std::ffi::c_void;
use std::mem::size_of;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use sysdefs::constants::lind_platform_const::{
    INIT_CAGEID, RAWPOSIX_CAGEID, THREEI_CAGEID, UNUSED_ARG, UNUSED_ID,
};
use sysdefs::constants::syscall_const::{
    EXEC_SYSCALL, EXIT_GROUP_SYSCALL, EXIT_SYSCALL, MMAP_SYSCALL, SIGACTION_SYSCALL,
};
use sysdefs::data::sys_struct::CloneArgStruct;
use threei::threei_const;
use typemap::datatype_conversion::sc_convert_ptr_to_host;
use wasmtime_lind_utils::LindCageManager;

// When set to true (via --no-interpose), context stacks are created without
// handlers, so all syscalls from inside the dlmopen namespace pass through to
// the kernel unintercepted.
pub static NO_INTERPOSE: AtomicBool = AtomicBool::new(false);

// Global LindCageManager shared with execute.rs. Set by init_mpk() before any
// cage is forked; accessed by mpk_clone_syscall_entry to increment the counter.
//FIXME: THIS is such a dumb name for a very dumb task. It just counts the cages that have been created.
pub static LIND_MANAGER: OnceLock<Arc<LindCageManager>> = OnceLock::new();

// glibc's x86-64 jmp_buf stores eight registers followed by the signal-mask
// flag and storage. The exported setjmp also saves the calling thread's mask.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct MpkJumpBuffer {
    pub(super) rbx: libc::c_long,
    pub(super) rbp: libc::c_long,
    pub(super) r12: libc::c_long,
    pub(super) r13: libc::c_long,
    pub(super) r14: libc::c_long,
    pub(super) r15: libc::c_long,
    pub(super) rsp: libc::c_long,
    pub(super) rip: libc::c_long,
    mask_was_saved: libc::c_int,
    mask_padding: libc::c_int,
    saved_mask: [libc::c_ulong; 16],
}

const _: () = assert!(size_of::<MpkJumpBuffer>() == 200);
const _: () = assert!(std::mem::offset_of!(MpkJumpBuffer, mask_was_saved) == 64);

unsafe extern "C" {
    fn setjmp(env: *mut libc::c_long) -> c_int;
    fn longjmp(env: *mut libc::c_long, value: c_int) -> !;
}

thread_local! {
    static GUEST_FORK_RETURNS: std::cell::Cell<[*mut MpkJumpBuffer; LIND_MPK_MAX_CONTEXTS]> =
        const { std::cell::Cell::new([std::ptr::null_mut(); LIND_MPK_MAX_CONTEXTS]) };
    /// Exit committed by Lind-IF `TerminateThread` on this OS thread:
    /// (exiting cage, status). For a forked cage this is its parent worker.
    static PENDING_EXIT: std::cell::Cell<Option<(u64, i32)>> = const { std::cell::Cell::new(None) };
    /// Cross-runtime exec committed by Lind-IF `ReleaseExecImage` on this OS
    /// thread. Runs in place of Core's `ThreadExited` when the pending exit
    /// is retired.
    static PENDING_HANDOFF: std::cell::RefCell<Option<lind_if::ExecHandoff>> =
        const { std::cell::RefCell::new(None) };
}

/// Commits the calling thread of `cage_id` to release the cage to another
/// runtime (Lind-IF `ReleaseExecImage`). Like an exit, it completes at the
/// thread's next scheduling point.
pub(crate) fn defer_exec_handoff(cage_id: u64, handoff: lind_if::ExecHandoff) {
    PENDING_HANDOFF.with(|pending| *pending.borrow_mut() = Some(handoff));
    defer_thread_exit(cage_id, 0);
}

/// Commits the calling thread of `cage_id` to exit with `status` (Lind-IF
/// `TerminateThread`). The thread is retired by [`retire_pending_exit`].
pub(crate) fn defer_thread_exit(cage_id: u64, status: i32) {
    PENDING_EXIT.with(|pending| pending.set(Some((cage_id, status))));
}

/// Whether the calling OS thread committed to exiting `cage_id`. Such a
/// thread receives no further signals.
pub(super) fn exit_pending(cage_id: u64) -> bool {
    PENDING_EXIT.with(|pending| matches!(pending.get(), Some((cage, _)) if cage == cage_id))
}

/// Scheduling point: retires a thread committed to exit by `TerminateThread`
/// once its syscall handler returned to the supervisor, so no frame on the
/// handler path (locks, guards, in-flight accounting) is skipped. With
/// `Some(cage_id)`, only an exit of that cage is retired, so an exit issued by
/// a grate on the cage's behalf completes only after the grate's handler
/// returned. Does not return if an exit is retired.
pub(super) fn retire_pending_exit(cage_id: Option<u64>) {
    let Some((exiting_cage, status)) = PENDING_EXIT.with(|pending| pending.get()) else {
        return;
    };
    if cage_id.is_some_and(|cage_id| cage_id != exiting_cage) {
        return;
    }
    PENDING_EXIT.with(|pending| pending.set(None));
    mpk_exit_thread(exiting_cage, status as u64);
    unreachable!("mpk_exit_thread returned");
}

struct GuestForkReturn(usize);

impl Drop for GuestForkReturn {
    fn drop(&mut self) {
        clear_guest_fork_return(self.0);
    }
}

/// Not inlined, so the TLS address is computed on the current thread: a fork
/// or thread child resumes a copied `with_guest_fork_return` frame on another
/// OS thread, where TLS addresses cached in that frame are the parent's.
#[inline(never)]
fn clear_guest_fork_return(context: usize) {
    GUEST_FORK_RETURNS.with(|returns| {
        let mut entries = returns.get();
        entries[context] = std::ptr::null_mut();
        returns.set(entries);
    });
}

pub(super) fn guest_fork_return(context: usize) -> Option<*mut MpkJumpBuffer> {
    GUEST_FORK_RETURNS.with(|returns| {
        returns
            .get()
            .get(context)
            .copied()
            .filter(|entry| !entry.is_null())
    })
}

thread_local! {
    /// Result a fork or thread child returns from its resumed guest entry.
    static GUEST_FORK_RESULT: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Record the result the calling child host thread returns from the guest
/// entry it resumes with `longjmp`.
#[inline(never)]
pub(super) fn set_guest_fork_result(result: i64) {
    GUEST_FORK_RESULT.with(|slot| slot.set(result));
}

/// Not inlined for the same reason as `clear_guest_fork_return`.
#[inline(never)]
fn take_guest_fork_result() -> i64 {
    GUEST_FORK_RESULT.with(|slot| slot.replace(0))
}

/// Keep the original guest entry alive while grates dispatch its syscall.
/// A forked child can return here without resuming the parent's grate frames.
#[inline(never)]
pub(super) fn with_guest_fork_return(dispatch: impl FnOnce() -> i64) -> i64 {
    let context = unsafe { (*current_context_stack()).current_context };
    assert!(context > 0 && context < LIND_MPK_MAX_CONTEXTS);
    let mut buffer = MpkJumpBuffer::default();
    GUEST_FORK_RETURNS.with(|returns| {
        let mut entries = returns.get();
        // exec replaces the guest without unwinding its old syscall entry.
        entries[context] = &mut buffer;
        returns.set(entries);
    });
    let _entry = GuestForkReturn(context);
    if unsafe { setjmp((&mut buffer as *mut MpkJumpBuffer).cast()) } != 0 {
        return take_guest_fork_result();
    }
    dispatch()
}

// ── Debug helpers ────────────────────────────────────────────────────────────

fn mpk_debug_enabled() -> bool {
    env::var_os("LIND_MPK_DEBUG").is_some()
}

fn mpk_debug(message: impl AsRef<str>) {
    if mpk_debug_enabled() {
        eprintln!("[lind-mpk] {}", message.as_ref());
    }
}

const ARCH_SET_GS_OP: i32 = 0x1001;
const ARCH_SET_FS_OP: i32 = 0x1002;
const ARCH_GET_FS_OP: i32 = 0x1003;
const ARCH_GET_GS_OP: i32 = 0x1004;
const ARCH_CET_STATUS_OP: i32 = 0x3001;
const ARCH_CET_DISABLE_OP: i32 = 0x3002;
const ARCH_CET_LOCK_OP: i32 = 0x3003;
const ARCH_CET_ALLOC_SHSTK_OP: i32 = 0x3004;

fn errno_negative_i64() -> i64 {
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL);
    -(errno as i64)
}

/// Cage memory `(base, size)` used to bounds-check guest-supplied FS values.
fn cage_memory_region(cageid: u64) -> Option<(usize, usize)> {
    // In a forked child process the child cage's runtime info is only
    // updated in the parent; the memory is the fork-inherited parent region.
    if CHILD_ACTIVE_CAGEID.load(Ordering::Acquire) == cageid {
        let (base, size) = *CHILD_MEMORY_REGION.get()?;
        return Some((base, size));
    }
    let mpk_info = mpk_running_cage(cageid)?;
    let (image, _) = mpk_info.running()?;
    if image.memory_base.is_null() {
        return None;
    }
    Some((image.memory_base as usize, image.memory_size))
}

/// arch_prctl(ARCH_SET_FS) from guest code: aliases the context stack onto
/// the page after the new TCB and makes `fs` the caller's FS. The trampoline
/// restores FS from the guest-FS slot on the supervisor stack before it
/// reaches the context stack through FS again, so the slot is updated too.
fn set_guest_fs_base(cageid: u64, fs: usize) -> anyhow::Result<()> {
    let (region_base, region_size) = cage_memory_region(cageid)
        .ok_or_else(|| anyhow::anyhow!("cage {cageid} has no MPK memory region"))?;
    let context_stack = current_context_stack();
    alias_context_stack(context_stack, cageid, fs, region_base, region_size)?;
    unsafe {
        let stack = &mut *context_stack;
        if stack.current_context == 0 || stack.current_context >= LIND_MPK_MAX_CONTEXTS {
            anyhow::bail!("arch_prctl(ARCH_SET_FS) outside of a trampoline call");
        }
        stack.contexts[stack.current_context - 1].fs_base = fs;
        let entered = &stack.contexts[stack.current_context];
        if entered.cage_id == 0 {
            let slot = entered.pkru_guest_fs_slot.guest_fs_slot;
            if !slot.is_null() {
                *slot = fs;
            }
        }
    }
    if let Some(mpk_info) = mpk_running_cage(cageid) {
        let (_, threads) = mpk_info.running()
            .ok_or_else(|| anyhow::anyhow!("cage {cageid} stopped running"))?;
        if let Some(thread) = threads.write().get_mut(&current_tid()) {
            thread.fs_base = fs;
        }
    }
    Ok(())
}

pub extern "C" fn mpk_arch_prctl_syscall_entry(
    cageid: u64,
    code_arg: u64,
    _code_arg_cageid: u64,
    addr_arg: u64,
    _addr_arg_cageid: u64,
    arg3: u64,
    _arg3_cageid: u64,
    arg4: u64,
    _arg4_cageid: u64,
    arg5: u64,
    _arg5_cageid: u64,
    arg6: u64,
    _arg6_cageid: u64,
) -> i64 {
    if arg3 != UNUSED_ARG || arg4 != UNUSED_ARG || arg5 != UNUSED_ARG || arg6 != UNUSED_ARG {
        return -(libc::EINVAL as i64);
    }

    let code = code_arg as i32;
    let supported = matches!(
        code,
        ARCH_SET_GS_OP
            | ARCH_SET_FS_OP
            | ARCH_GET_FS_OP
            | ARCH_GET_GS_OP
            | ARCH_CET_STATUS_OP
            | ARCH_CET_DISABLE_OP
            | ARCH_CET_LOCK_OP
            | ARCH_CET_ALLOC_SHSTK_OP
    );
    if !supported {
        return -(libc::EINVAL as i64);
    }
    if code == ARCH_SET_FS_OP {
        return match set_guest_fs_base(cageid, addr_arg as usize) {
            Ok(()) => 0,
            Err(error) => {
                mpk_debug(format!(
                    "arch_prctl(ARCH_SET_FS, {addr_arg:#x}) rejected: {error}"
                ));
                -(libc::EINVAL as i64)
            }
        };
    }
    // GS is reserved for the supervisor.
    if code == ARCH_SET_GS_OP {
        return 0;
    }

    let ret = unsafe {
        libc::syscall(
            libc::SYS_arch_prctl,
            code as libc::c_long,
            addr_arg as libc::c_long,
        )
    };
    if ret == -1 {
        errno_negative_i64()
    } else {
        ret as i64
    }
}

pub fn register_arch_prctl_syscall_handler() -> anyhow::Result<()> {
    let ret = threei::register_handler(
        UNUSED_ID,
        THREEI_CAGEID,
        INIT_CAGEID,
        libc::SYS_arch_prctl as u64,
        threei_const::RUNTIME_TYPE_MPK,
        RAWPOSIX_CAGEID,
        mpk_arch_prctl_syscall_entry as *const () as u64,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    );

    if ret != 0 {
        anyhow::bail!("registering MPK arch_prctl handler failed: {}", ret);
    }
    Ok(())
}

pub extern "C" fn mpk_set_tid_address_syscall_entry(
    cageid: u64,
    tidptr_arg: u64,
    _tidptr_arg_cageid: u64,
    arg2: u64,
    _arg2_cageid: u64,
    arg3: u64,
    _arg3_cageid: u64,
    arg4: u64,
    _arg4_cageid: u64,
    arg5: u64,
    _arg5_cageid: u64,
    arg6: u64,
    _arg6_cageid: u64,
) -> i64 {
    if arg2 != UNUSED_ARG
        || arg3 != UNUSED_ARG
        || arg4 != UNUSED_ARG
        || arg5 != UNUSED_ARG
        || arg6 != UNUSED_ARG
    {
        return -(libc::EINVAL as i64);
    }

    let os_tid = current_tid();
    // Cleared and futex-woken at thread exit, so store the host address.
    let tidptr_arg = sc_convert_ptr_to_host(tidptr_arg, _tidptr_arg_cageid);
    if get_cage(cageid).is_none() {
        return -(libc::ESRCH as i64);
    }
    let Some(mpk_info) = mpk_running_cage(cageid) else {
        return -(libc::EINVAL as i64);
    };

    let Some((_, thread_map)) = mpk_info.running() else {
        return -(libc::EINVAL as i64);
    };
    let threads = thread_map.write();

    if let Some(thread) = threads.get(&os_tid) {
        thread
            .thread_info
            .child_tid
            .store(tidptr_arg, Ordering::SeqCst);
        return os_tid as i64;
    }

    // forked children may inherit a copied map keyed by the parent's tid.
    // After fork there is a single surviving thread, so update that entry.
    if threads.len() == 1 {
        if let Some((_old_tid, thread)) = threads.iter().next() {
            thread
                .thread_info
                .child_tid
                .store(tidptr_arg, Ordering::SeqCst);
            return os_tid as i64;
        }
    }

    -(libc::ESRCH as i64)
}

pub fn register_set_tid_address_syscall_handler() -> anyhow::Result<()> {
    let ret = threei::register_handler(
        UNUSED_ID,
        THREEI_CAGEID,
        INIT_CAGEID,
        libc::SYS_set_tid_address as u64,
        threei_const::RUNTIME_TYPE_MPK,
        RAWPOSIX_CAGEID,
        mpk_set_tid_address_syscall_entry as *const () as u64,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    );

    if ret != 0 {
        anyhow::bail!("registering MPK set_tid_address handler failed: {}", ret);
    }
    Ok(())
}

/// Lind-specific mmap flag used by glibc's `_dl_allocate_tls_storage` for static
/// TLS mappings (see glibc's `syscall-interpose.h`). The guest TCB ends in the
/// last page of such a mapping; the glibc trampolines expect the per-thread
/// supervisor context stack in the page directly after it.
pub const MAP_LIND_TLS: u64 = 0x200000;

pub extern "C" fn mpk_mmap_syscall_entry(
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
    let mut len_arg = len_arg;
    let mut flags_arg = flags_arg;

    if flags_arg & MAP_LIND_TLS != 0 {
        // Strip the Lind-only flag and extend the mapping by one blank page at
        // the first page boundary after the guest TCB. The context stack is
        // aliased onto it once the TCB is installed (see `alias_context_stack`).
        // The alias keeps the supervisor protection key 0, so with MPK the
        // guest cannot access its own context stack.
        // TODO: glibc only munmaps the TLS part, so the extra page outlives
        // the thread's TLS.
        flags_arg &= !MAP_LIND_TLS;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let Some(rounded_len) = len_arg
            .checked_add(page_size - 1)
            .map(|len| len & !(page_size - 1))
            .and_then(|len| len.checked_add(page_size))
        else {
            return -(libc::ENOMEM as i64);
        };
        len_arg = rounded_len;
    }

    rawposix::fs_calls::mmap_syscall(
        cageid,
        addr_arg,
        addr_cageid,
        len_arg,
        len_cageid,
        prot_arg,
        prot_cageid,
        flags_arg,
        flags_cageid,
        vfd_arg,
        vfd_cageid,
        off_arg,
        off_cageid,
    )
}

pub fn register_mmap_syscall_handler() -> anyhow::Result<()> {
    let ret = threei::register_handler(
        UNUSED_ID,
        THREEI_CAGEID,
        INIT_CAGEID,
        MMAP_SYSCALL as u64,
        threei_const::RUNTIME_TYPE_MPK,
        RAWPOSIX_CAGEID,
        mpk_mmap_syscall_entry as *const () as u64,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
        UNUSED_ARG,
        UNUSED_ID,
    );

    if ret != 0 {
        anyhow::bail!("registering MPK mmap handler failed: {}", ret);
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
pub(super) fn current_host_rsp() -> usize {
    let rsp: usize;
    unsafe {
        asm!(
            "mov %rsp, {out}",
            out = out(reg) rsp,
            options(nostack, preserves_flags, att_syntax),
        );
    }
    rsp
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn current_host_rsp() -> usize {
    0
}

#[cfg(target_arch = "x86_64")]
pub(super) fn current_pointer_guard() -> u64 {
    let stack_guard: u64;
    unsafe {
        asm!(
            "mov %fs:0x30, {stack_guard}",
            stack_guard = out(reg) stack_guard,
            options(nostack, preserves_flags, att_syntax)
        );
    }
    stack_guard
}

#[cfg(target_arch = "x86_64")]
pub(super) fn relocate_mangled_stack_pointer(
    pointer: libc::c_long,
    delta: isize,
    source_pointer_guard: u64,
    target_pointer_guard: u64,
) -> libc::c_long {
    let mangled = pointer as u64;
    let unmangled = mangled.rotate_right(17) ^ source_pointer_guard;
    let relocated = unmangled.wrapping_add(delta as u64);
    let remangled = (relocated ^ target_pointer_guard).rotate_left(17);
    mpk_debug(format!(
        "ptr mangle: mangled={:#x}, source_guard={:#x}, unmangled={:#x}, delta={:#x}, relocated={:#x}, target_guard={:#x}, remangled={:#x}",
        mangled, source_pointer_guard, unmangled, delta, relocated, target_pointer_guard, remangled,
    ));
    remangled as libc::c_long
}

struct CloneThreadLaunch {
    tid_sender: std::sync::mpsc::SyncSender<libc::pid_t>,
    start_receiver: std::sync::mpsc::Receiver<()>,
    new_gs_data_addr: usize,
    new_stack_base_addr: usize,
    jump_buffer_addr: usize,
    old_stack_base: usize,
    parent_pointer_guard: u64,
    registered_cage_ids: std::collections::HashSet<u64>,
    thread_info: Arc<MpkThreadInfo>,
    guest_stack: (usize, usize),
    gs_base: usize,
    child_result: i64,
}

fn mpk_clone_thread_entry(launch: CloneThreadLaunch) -> i32 {
    let CloneThreadLaunch {
        tid_sender,
        start_receiver,
        new_gs_data_addr,
        new_stack_base_addr,
        jump_buffer_addr,
        old_stack_base,
        parent_pointer_guard,
        registered_cage_ids,
        thread_info,
        guest_stack,
        gs_base,
        child_result,
    } = launch;
    thread_info
        .exit_stack
        .store(current_host_rsp(), Ordering::Release);
    let tid = current_tid();
    if tid_sender.send(tid).is_err() || start_receiver.recv().is_err() {
        return -libc::EAGAIN;
    }
    gs_fork::record_guest_stack(tid, guest_stack.0, guest_stack.1);
    let new_gs_data = new_gs_data_addr as *mut MPKSupervisorCtxStack;
    unsafe {
        (*new_gs_data).os_tid = tid as u64;
    }

    current_ctx_stack.set(new_gs_data);
    let caller_context = unsafe {
        let gs_data = &*new_gs_data;
        assert!(
            gs_data.current_context > 0 && gs_data.current_context < LIND_MPK_MAX_CONTEXTS,
            "mpk_clone: supervisor context index out of bounds"
        );
        gs_data.contexts[gs_data.current_context - 1]
    };
    let mut cage_fs_bases = std::collections::HashMap::new();
    for cage_id in registered_cage_ids {
        if get_cage(cage_id).is_none() {
            panic!("mpk_clone: cage {} not found", cage_id);
            return -EINVAL;
        }
        let mut cage_info = MpkCageThreadInfo {
            thread_info: Arc::clone(&thread_info),
            grate_cage_id: cage_id,
            stack_addr: std::sync::atomic::AtomicUsize::new(0),
            stack_base: 0,
            stack_size: 0,
            fs_base: 0,
            dtv: std::ptr::null_mut(),
            dtv_size: 0,
        };
        cage_info.thread_info.register_cage(cage_id);
        if let Err(error) = cage_info.allocate_grate_stack() {
            panic!(
                "mpk_clone: grate stack allocation failed for tid={}: {}",
                tid, error
            );
            return -EINVAL;
        }
        let Some(mpk_info) = mpk_running_cage(cage_id) else {
            panic!("mpk_clone: cage runtime changed while creating thread");
            return -EINVAL;
        };
        let (image, threads) = mpk_info.running()
            .expect("mpk_clone: cage stopped running while creating thread");
        if cage_id == caller_context.cage_id {
            // The caller supplies a distinct guest thread descriptor via
            // CLONE_SETTLS; glibc reserved the page after it (MAP_LIND_TLS).
            cage_info.fs_base = caller_context.fs_base;
            if let Err(error) = thread_info.alias_context_stack(
                cage_id,
                cage_info.fs_base,
                image.memory_base as usize,
                image.memory_size,
            ) {
                panic!(
                    "mpk_clone: context-stack TLS initialization failed for cage {} and tid={}: {}",
                    cage_id, tid, error
                );
                return -EINVAL;
            }
        } else {
            if let Err(error) = cage_info.initialize_grate_tls(&image) {
                panic!(
                    "mpk_clone: TLS initialization failed for cage {} and tid={}: {}",
                    cage_id, tid, error
                );
                return -EINVAL;
            }
        }
        cage_fs_bases.insert(cage_id, cage_info.fs_base);
        threads.write().insert(tid, cage_info);
    }

    let copied_jump_buffer =
        (new_stack_base_addr + (jump_buffer_addr - old_stack_base)) as *mut MpkJumpBuffer;
    unsafe {
        let child_pointer_guard = current_pointer_guard();
        let stack_delta = new_stack_base_addr as isize - old_stack_base as isize;
        let supervisor_fs_base: usize;
        asm!(
            "rdfsbase {}",
            out(reg) supervisor_fs_base,
            options(nostack, preserves_flags, att_syntax)
        );
        relocate_cloned_contexts(
            &mut *new_gs_data,
            old_stack_base,
            new_stack_base_addr,
            thread_info.supervisor_stack_size,
            supervisor_fs_base,
            &cage_fs_bases,
        );

        (*copied_jump_buffer).rsp = relocate_mangled_stack_pointer(
            (*copied_jump_buffer).rsp,
            stack_delta,
            parent_pointer_guard,
            child_pointer_guard,
        );
        (*copied_jump_buffer).rbp = relocate_mangled_stack_pointer(
            (*copied_jump_buffer).rbp,
            stack_delta,
            parent_pointer_guard,
            child_pointer_guard,
        );
        (*copied_jump_buffer).rip = relocate_mangled_stack_pointer(
            (*copied_jump_buffer).rip,
            0,
            parent_pointer_guard,
            child_pointer_guard,
        );
        set_guest_fork_result(child_result);
        gs_fork::set_gs_base(gs_base);
        longjmp(copied_jump_buffer as *mut libc::c_long, 1);
    }
}

fn prepare_clone_caller_context(gs_data: &mut MPKSupervisorCtxStack, args: &CloneArgStruct) {
    assert!(
        gs_data.current_context > 0 && gs_data.current_context < LIND_MPK_MAX_CONTEXTS,
        "mpk_clone: supervisor context index out of bounds"
    );
    let caller = &mut gs_data.contexts[gs_data.current_context - 1];
    caller.rsp = args.stack + args.stack_size;
    caller.fs_base = args.tls as usize;
}

fn validate_clone_tls(
    gs_data: &MPKSupervisorCtxStack,
    args: &CloneArgStruct,
) -> anyhow::Result<()> {
    if gs_data.current_context == 0 || gs_data.current_context >= LIND_MPK_MAX_CONTEXTS {
        anyhow::bail!("mpk_clone: supervisor context index out of bounds");
    }
    let parent_fs = gs_data.contexts[gs_data.current_context - 1].fs_base;
    if args.flags & CLONE_SETTLS as u64 == 0 || args.tls == 0 || args.tls as usize == parent_fs {
        anyhow::bail!(
            "mpk_clone: thread clones require CLONE_SETTLS with distinct non-null guest TLS"
        );
    }
    Ok(())
}

pub(super) fn relocate_cloned_contexts(
    gs_data: &mut MPKSupervisorCtxStack,
    old_stack_base: usize,
    new_stack_base: usize,
    stack_size: usize,
    supervisor_fs_base: usize,
    cage_fs_bases: &std::collections::HashMap<u64, usize>,
) {
    assert!(
        gs_data.current_context < LIND_MPK_MAX_CONTEXTS,
        "mpk_clone: supervisor context index out of bounds"
    );
    let stack_delta = new_stack_base as isize - old_stack_base as isize;
    let old_stack_start = old_stack_base + CAGE_STACK_GUARD;
    let old_stack_end = old_stack_base + stack_size;
    for (i, context) in gs_data.contexts.iter_mut().enumerate() {
        if context.cage_id == 0 {
            context.fs_base = supervisor_fs_base;
        } else if i <= gs_data.current_context {
            context.fs_base = *cage_fs_bases
                .get(&context.cage_id)
                .expect("mpk_clone: active cage has no child TLS");
        }

        let rsp = context.rsp as usize;
        if i > gs_data.current_context || !(old_stack_start..=old_stack_end).contains(&rsp) {
            continue;
        }
        let relocated_rsp = (rsp as isize + stack_delta) as u64;
        mpk_debug(&format!(
            "mpk_clone: adjusting stack pointer for context {}: rsp = {:#x}, new rsp = {:#x}",
            i, rsp, relocated_rsp
        ));
        context.rsp = relocated_rsp;
    }

    // Every supervisor context entered from a guest trampoline records the
    // supervisor-stack slot holding the caller's FS base, which the guest
    // return path restores before it reaches the context stack through FS.
    // The copied slots still hold the parent's FS; install the child's so each
    // guest return path unwinds the child's context stack (aliased after the
    // child's TCB).
    for i in 1..=gs_data.current_context {
        if gs_data.contexts[i].cage_id != 0 {
            continue;
        }
        let slot = unsafe { gs_data.contexts[i].pkru_guest_fs_slot.guest_fs_slot } as usize;
        if slot % size_of::<usize>() != 0 || !(old_stack_start..old_stack_end).contains(&slot) {
            continue;
        }
        let caller_fs = gs_data.contexts[i - 1].fs_base;
        let relocated_slot = (slot as isize + stack_delta) as *mut usize;
        mpk_debug(&format!(
            "mpk_clone: context {} guest-FS slot {:#x} -> {:#x} = {:#x}",
            i, slot, relocated_slot as usize, caller_fs
        ));
        unsafe {
            *relocated_slot = caller_fs;
        }
        gs_data.contexts[i].pkru_guest_fs_slot.guest_fs_slot = relocated_slot;
    }
}

#[cfg(test)]
mod guest_fork_return_tests {
    use super::*;

    struct TestContext {
        stack: Box<MPKSupervisorCtxStack>,
        previous: *mut MPKSupervisorCtxStack,
    }

    impl TestContext {
        fn new() -> Self {
            let mut stack = Box::new(MPKSupervisorCtxStack::new(0, InterposeHandlers::default()));
            stack.current_context = 1;
            let previous = current_ctx_stack.replace(&mut *stack);
            Self { stack, previous }
        }
    }

    impl Drop for TestContext {
        fn drop(&mut self) {
            current_ctx_stack.set(self.previous);
        }
    }

    #[test]
    fn setjmp_writes_the_signal_mask_flag_inside_its_buffer() {
        #[repr(C)]
        struct GuardedBuffer {
            buffer: MpkJumpBuffer,
            canary: u64,
        }
        let mut guarded = GuardedBuffer {
            buffer: MpkJumpBuffer {
                mask_was_saved: -1,
                ..MpkJumpBuffer::default()
            },
            canary: u64::MAX,
        };
        assert_eq!(
            unsafe { setjmp((&mut guarded.buffer as *mut MpkJumpBuffer).cast()) },
            0
        );
        assert_eq!(guarded.buffer.mask_was_saved, 1);
        assert_eq!(guarded.canary, u64::MAX);
    }

    #[test]
    fn nested_guest_entries_keep_the_original_fork_return() {
        let mut context = TestContext::new();
        let result = with_guest_fork_return(|| {
            let original = guest_fork_return(1).unwrap();
            context.stack.current_context = 3;
            let result = with_guest_fork_return(|| {
                assert_eq!(guest_fork_return(1), Some(original));
                assert_ne!(guest_fork_return(3).unwrap(), original);
                10
            });
            context.stack.current_context = 1;
            assert!(guest_fork_return(3).is_none());
            result
        });
        assert_eq!(result, 10);
        assert!(guest_fork_return(1).is_none());
    }

    #[test]
    fn fork_child_bypasses_the_grate_continuation() {
        let _context = TestContext::new();
        let result = with_guest_fork_return(|| {
            unsafe { longjmp(guest_fork_return(1).unwrap().cast(), 1) };
        });
        assert_eq!(result, 0);
        assert!(guest_fork_return(1).is_none());
    }
}

#[cfg(test)]
mod clone_context_tests {
    use super::*;
    use crate::lind_mpk::RuntimeInfo::MPKSupervisorContext;

    fn context_stack() -> MPKSupervisorCtxStack {
        let mut gs_data = MPKSupervisorCtxStack::new(0, InterposeHandlers::default());
        gs_data.current_context = 1;
        gs_data.contexts[0].cage_id = 1;
        gs_data.contexts[0].fs_base = 0x1110;
        gs_data
    }

    #[test]
    fn clone_settls_uses_supplied_guest_fs() {
        for tls in [0x2220, 0x3330] {
            let mut gs_data = context_stack();
            let args = CloneArgStruct {
                flags: (CLONE_VM | CLONE_SETTLS) as u64,
                stack: 0x8000,
                stack_size: 0x1000,
                tls,
                ..CloneArgStruct::default()
            };
            validate_clone_tls(&gs_data, &args).unwrap();
            prepare_clone_caller_context(&mut gs_data, &args);
            assert_eq!(gs_data.contexts[0].fs_base, tls as usize);
            assert_eq!(gs_data.contexts[0].rsp, 0x9000);
        }
    }

    #[test]
    fn clone_without_settls_is_rejected() {
        let gs_data = context_stack();
        let args = CloneArgStruct {
            flags: CLONE_VM as u64,
            tls: 0x2220,
            ..CloneArgStruct::default()
        };
        assert!(validate_clone_tls(&gs_data, &args).is_err());
    }

    #[test]
    fn clone_null_or_shared_tls_is_rejected() {
        let gs_data = context_stack();
        for tls in [0, gs_data.contexts[0].fs_base as u64] {
            let args = CloneArgStruct {
                flags: (CLONE_VM | CLONE_SETTLS) as u64,
                tls,
                ..CloneArgStruct::default()
            };
            assert!(validate_clone_tls(&gs_data, &args).is_err());
        }
    }

    #[test]
    fn clone_relocates_stacks_and_refreshes_nested_context_tls() {
        let mut gs_data = context_stack();
        gs_data.current_context = 5;
        for i in [1, 3, 5] {
            gs_data.contexts[i].rsp = 0x11000 + (i as u64 * 0x100);
            gs_data.contexts[i].fs_base = 0x3330;
        }
        // TLS must be refreshed even if this supervisor RSP is not relocated.
        gs_data.contexts[3].rsp = 0x50000;
        for i in [2, 4] {
            gs_data.contexts[i].cage_id = 2;
            gs_data.contexts[i].fs_base = 0x4440;
            gs_data.contexts[i].rsp = 0x60000;
        }
        let cage_fs_bases = std::collections::HashMap::from([(1, 0x2220), (2, 0x5550)]);
        relocate_cloned_contexts(
            &mut gs_data,
            0x10000,
            0x20000,
            0x10000,
            0x7770,
            &cage_fs_bases,
        );
        assert_eq!(gs_data.contexts[0].fs_base, 0x2220);
        for i in [2, 4] {
            assert_eq!(gs_data.contexts[i].fs_base, 0x5550);
            assert_eq!(gs_data.contexts[i].rsp, 0x60000);
        }
        for context in &gs_data.contexts {
            if context.cage_id == 0 {
                assert_eq!(context.fs_base, 0x7770);
            }
        }
        assert_eq!(gs_data.contexts[1].rsp, 0x21100);
        assert_eq!(gs_data.contexts[3].rsp, 0x50000);
        assert_eq!(gs_data.contexts[5].rsp, 0x21500);
    }

    #[test]
    fn clone_rewrites_guest_fs_slots_on_supervisor_stack() {
        let words = (CAGE_STACK_GUARD + 0x1000) / size_of::<usize>();
        let old_stack = vec![0usize; words];
        let mut new_stack = vec![0usize; words];
        let old_base = old_stack.as_ptr() as usize;
        let new_base = new_stack.as_mut_ptr() as usize;
        let stack_size = words * size_of::<usize>();
        let slot_at =
            |base: usize, index: usize| (base + CAGE_STACK_GUARD + index * 8) as *mut usize;

        let mut gs_data = context_stack();
        gs_data.current_context = 3;
        gs_data.contexts[2].cage_id = 2;
        gs_data.contexts[1].pkru_guest_fs_slot.guest_fs_slot = slot_at(old_base, 10);
        gs_data.contexts[3].pkru_guest_fs_slot.guest_fs_slot = slot_at(old_base, 20);
        // Inactive or out-of-range values are left alone.
        gs_data.contexts[5].pkru_guest_fs_slot.guest_fs_slot = slot_at(old_base, 30);
        gs_data.contexts[2].pkru_guest_fs_slot.pkru = 0x55;

        let cage_fs_bases = std::collections::HashMap::from([(1, 0x2_2340), (2, 0x5_5f40)]);
        relocate_cloned_contexts(
            &mut gs_data,
            old_base,
            new_base,
            stack_size,
            0x7770,
            &cage_fs_bases,
        );

        unsafe {
            assert_eq!(
                gs_data.contexts[1].pkru_guest_fs_slot.guest_fs_slot,
                slot_at(new_base, 10)
            );
            assert_eq!(
                gs_data.contexts[3].pkru_guest_fs_slot.guest_fs_slot,
                slot_at(new_base, 20)
            );
            assert_eq!(
                gs_data.contexts[5].pkru_guest_fs_slot.guest_fs_slot,
                slot_at(old_base, 30)
            );
            assert_eq!(gs_data.contexts[2].pkru_guest_fs_slot.pkru, 0x55);
            // Each slot receives the child FS of the context below it.
            assert_eq!(*slot_at(new_base, 10), 0x2_2340);
            assert_eq!(*slot_at(new_base, 20), 0x5_5f40);
            assert_eq!(*slot_at(new_base, 30), 0);
        }
        assert!(old_stack.iter().all(|&word| word == 0));
    }
}

/// replaces any occurrence of the old cage in the supervisor context stack with the new cage id.
/// This is used in the context of fork to return to a child cage
fn update_active_cage_context(cageid: u64, old_cageid: u64) {
    let gs_data = current_context_stack();
    let current_context_index = unsafe { (*gs_data).current_context };

    assert!(
        current_context_index < LIND_MPK_MAX_CONTEXTS,
        "mpk: current context index out of bounds: {}",
        current_context_index
    );
    unsafe {
        for context in &mut (*gs_data).contexts {
            if context.cage_id == old_cageid {
                context.cage_id = cageid;
            }
        }
    }
}

// ── Wire format for cross-socket syscall forwarding ──────────────────────────
// Both SyscallMsg and SyscallResp are POD; SOCK_SEQPACKET preserves boundaries.

#[repr(C)]
struct SyscallMsg {
    msg_kind: u64,
    syscall_num: u64,
    syscall_name: u64,
    self_cageid: u64,
    target_cageid: u64,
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
}

#[repr(C)]
struct SyscallResp {
    resp_kind: u64,
    retval: i64,
    execute_on_client: u64,
}

const MSG_KIND_SYSCALL: u64 = 1;
const MSG_KIND_FETCH_PENDING_SIGNAL: u64 = 2;
const RESP_KIND_SYSCALL: u64 = 1;
const RESP_KIND_FETCH_PENDING_SIGNAL: u64 = 2;

// Per-process fd used by the child's syscall handler to reach the parent's
// worker thread.  Set once in the child immediately after fork; never mutated
// again in that process.
//
// Using a plain static instead of thread_local because after fork there is
// exactly one thread in the child and we never spawn any before we set this.
static CHILD_SOCKET_FD: AtomicI32 = AtomicI32::new(-1);
static CHILD_ACTIVE_CAGEID: AtomicU64 = AtomicU64::new(0);
/// Memory region `(base, size)` of the active cage in a forked child process.
static CHILD_MEMORY_REGION: OnceLock<(usize, usize)> = OnceLock::new();

fn helper_take_pending_signal(cageid: u64) -> i32 {
    let Some(cage) = get_cage(cageid) else {
        return 0;
    };
    let mut pending = cage.pending_signals.write();
    let blocked = cage.sigset.load(Ordering::Acquire);
    let signal = pending
        .iter()
        .position(|&signo| blocked & cage::signal::convert_signal_mask(signo) == 0)
        .map_or(0, |index| pending.remove(index));
    drop(pending);
    cage::signal_epoch_reset_if_no_pending(cageid);
    signal
}

extern "C" fn child_sigusr2_handler(_signo: i32) {
    let fd = CHILD_SOCKET_FD.load(Ordering::Acquire);
    let cageid = CHILD_ACTIVE_CAGEID.load(Ordering::Acquire);
    if fd < 0 || cageid == 0 {
        return;
    }

    let req = SyscallMsg {
        msg_kind: MSG_KIND_FETCH_PENDING_SIGNAL,
        syscall_num: 0,
        syscall_name: 0,
        self_cageid: cageid,
        target_cageid: cageid,
        arg1: 0,
        arg1_cageid: cageid,
        arg2: 0,
        arg2_cageid: cageid,
        arg3: 0,
        arg3_cageid: cageid,
        arg4: 0,
        arg4_cageid: cageid,
        arg5: 0,
        arg5_cageid: cageid,
        arg6: 0,
        arg6_cageid: cageid,
    };
    let sent = unsafe {
        libc::send(
            fd,
            &req as *const SyscallMsg as *const libc::c_void,
            size_of::<SyscallMsg>(),
            0,
        )
    };
    if sent as usize != size_of::<SyscallMsg>() {
        return;
    }

    let mut resp = SyscallResp {
        resp_kind: 0,
        retval: 0,
        execute_on_client: 0,
    };
    let recvd = unsafe {
        libc::recv(
            fd,
            &mut resp as *mut SyscallResp as *mut libc::c_void,
            size_of::<SyscallResp>(),
            0,
        )
    };
    if recvd as usize != size_of::<SyscallResp>()
        || resp.resp_kind != RESP_KIND_FETCH_PENDING_SIGNAL
    {
        return;
    }

    let signo = resp.retval as i32;
    if signo <= 0 || signo >= 32 {
        return;
    }

    if let Some(cage) = get_cage(cageid) {
        cage.pending_signals.write().push(signo);
    }

    // the child syscall handler does not obtain any lock so we can directly handle the signal here.
    handle_signal(cageid, None);
}

fn install_child_sigusr2_handler() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = child_sigusr2_handler as usize;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut()) != 0 {
            eprintln!(
                "[lind-mpk] child: failed to install SIGUSR2 handler: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// Syscall handler installed in the **child** process after fork.
///
/// Every syscall issued inside the child's dlmopen namespace is serialised over
/// the SOCK_SEQPACKET socket and dispatched by the parent's worker thread via
/// `threei::make_syscall`.  The child blocks on `recv` until the response
/// arrives, preserving synchronous POSIX semantics.
unsafe extern "C" fn child_syscall_handler(
    a1: i64,
    a2: i64,
    a3: i64,
    a4: i64,
    a5: i64,
    a6: i64,
    _nargs: i32,
    number: i64,
    cage_id: u64,
) -> i64 {
    let fd = CHILD_SOCKET_FD.load(Ordering::Acquire);
    assert!(fd >= 0, "[child_syscall_handler] socket fd not initialised");

    let msg = SyscallMsg {
        msg_kind: MSG_KIND_SYSCALL,
        syscall_num: number as u64,
        syscall_name: 0,
        self_cageid: cage_id,
        target_cageid: cage_id,
        arg1: a1 as u64,
        arg1_cageid: cage_id,
        arg2: a2 as u64,
        arg2_cageid: cage_id,
        arg3: a3 as u64,
        arg3_cageid: cage_id,
        arg4: a4 as u64,
        arg4_cageid: cage_id,
        arg5: a5 as u64,
        arg5_cageid: cage_id,
        arg6: a6 as u64,
        arg6_cageid: cage_id,
    };

    // Send the syscall request – blocking; no MSG_DONTWAIT.
    let sent = libc::send(
        fd,
        &msg as *const SyscallMsg as *const libc::c_void,
        size_of::<SyscallMsg>(),
        0,
    );
    assert!(
        sent as usize == size_of::<SyscallMsg>(),
        "[child_syscall_handler] send failed: {}",
        std::io::Error::last_os_error()
    );

    //don't expect return value for exec and exit, just loop and wait for kill signal from parent
    if (number == EXIT_SYSCALL as i64)
        || (number == EXEC_SYSCALL as i64)
        || (number == EXIT_GROUP_SYSCALL as i64)
    {
        loop {
            std::thread::park();
        }
    }

    // Block until the parent's worker thread sends back the result.
    let mut resp = SyscallResp {
        resp_kind: 0,
        retval: 0,
        execute_on_client: 0,
    };
    let recvd = libc::recv(
        fd,
        &mut resp as *mut SyscallResp as *mut libc::c_void,
        size_of::<SyscallResp>(),
        0, // blocking – no MSG_DONTWAIT
    );
    assert!(
        recvd as usize == size_of::<SyscallResp>() && resp.resp_kind == RESP_KIND_SYSCALL,
        "[child_syscall_handler] recv failed: {}",
        std::io::Error::last_os_error()
    );

    if resp.execute_on_client != 0 {
        // Mirror selected syscalls in the child process to keep child-local
        // process state in sync with the helper-dispatched call.
        return threei::make_syscall(
            cage_id,
            msg.syscall_num,
            msg.syscall_name,
            msg.target_cageid,
            msg.arg1,
            msg.arg1_cageid,
            msg.arg2,
            msg.arg2_cageid,
            msg.arg3,
            msg.arg3_cageid,
            msg.arg4,
            msg.arg4_cageid,
            msg.arg5,
            msg.arg5_cageid,
            msg.arg6,
            msg.arg6_cageid,
        );
    }

    resp.retval
}

/// Callback installed in the child process for glibc's make_threei_call.
///
/// The complete call is sent to the parent's worker so cage and pointer
/// translation metadata is preserved across the process boundary.
extern "C" fn child_make_threei_call_handler(
    self_cageid: u64,
    syscall_num: u64,
    syscall_name: u64,
    target_cageid: u64,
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
    let fd = CHILD_SOCKET_FD.load(Ordering::Acquire);
    assert!(
        fd >= 0,
        "[child_make_threei_call_handler] socket fd not initialised"
    );

    let msg = SyscallMsg {
        msg_kind: MSG_KIND_SYSCALL,
        syscall_num,
        syscall_name,
        self_cageid,
        target_cageid,
        arg1,
        arg1_cageid,
        arg2,
        arg2_cageid,
        arg3,
        arg3_cageid,
        arg4,
        arg4_cageid,
        arg5,
        arg5_cageid,
        arg6,
        arg6_cageid,
    };
    unsafe {
        let sent = libc::send(
            fd,
            &msg as *const SyscallMsg as *const libc::c_void,
            size_of::<SyscallMsg>(),
            0,
        );
        assert!(
            sent as usize == size_of::<SyscallMsg>(),
            "[child_make_threei_call_handler] send failed: {}",
            std::io::Error::last_os_error()
        );

        let mut resp = SyscallResp {
            resp_kind: 0,
            retval: 0,
            execute_on_client: 0,
        };
        let recvd = libc::recv(
            fd,
            &mut resp as *mut SyscallResp as *mut libc::c_void,
            size_of::<SyscallResp>(),
            0,
        );
        assert!(
            recvd as usize == size_of::<SyscallResp>() && resp.resp_kind == RESP_KIND_SYSCALL,
            "[child_make_threei_call_handler] recv failed: {}",
            std::io::Error::last_os_error()
        );

        resp.retval
    }
}

/// Clone entry of Lind-IF `DuplicateThread`: forks the calling cage into
/// `child_cageid` (a GS fork), or creates thread `new_tid` when the clone
/// arguments request CLONE_VM. The new continuation returns `child_result`
/// to the guest. Returns the child cage ID or thread ID, or a negative errno.
pub(super) fn mpk_clone(
    clone_arg: u64,
    clone_arg_cageid: u64,
    parent_cageid: u64,
    child_cageid: u64,
    new_tid: u32,
    child_result: i64,
    copier: Option<Arc<dyn lind_if::VmmapCopier>>,
) -> i32 {
    // Children resume at the guest syscall entry (`with_guest_fork_return`)
    // of the current context and return `child_result` to the guest from there. They must
    // not return through the frames between that entry and this handler: the
    // child runs on a copy of the parent's supervisor stack, so those frames
    // (3i, RawPOSIX, the boot shim, and `LindRuntime::duplicate_thread`) may
    // still refer to the parent's stack, e.g. for results returned in memory.
    let context = unsafe { (*current_context_stack()).current_context };
    let Some(jump_buffer) = guest_fork_return(context) else {
        panic!("mpk_clone: clone was not issued from a guest syscall entry");
        return -EINVAL;
    };

    let result = inner_mpk_clone_syscall_entry(
        clone_arg,
        clone_arg_cageid,
        parent_cageid,
        child_cageid,
        jump_buffer,
        new_tid,
        child_result,
        copier,
    );
    result
}
/// Called from the custom glibc inside the isolated dlmopen namespace when the
/// guest program invokes `clone`/`fork`.
///
/// Post-conditions (both parent and child return `child_cageid as i32`):
/// - A fresh cage ID is allocated and the parent's fdtable is copied for the child.
/// - The OS process is forked.
/// - **Parent**: a dedicated worker thread is spawned that blocks on `recv` and
///   dispatches every incoming `SyscallMsg` through `threei::make_syscall` on
///   behalf of the child cage, then sends the `SyscallResp` back.
/// - **Child**: the context-stack handlers are replaced with
///   `child_syscall_handler`, which forwards every syscall over the socket.
fn inner_mpk_clone_syscall_entry(
    _clone_arg: u64,
    _clone_arg_cageid: u64,
    _parent_cageid: u64,
    _child_cageid_hint: u64,
    jump_buffer: *mut MpkJumpBuffer,
    new_tid: u32,
    child_result: i64,
    copier: Option<Arc<dyn lind_if::VmmapCopier>>,
) -> i32 {
    // The clone arguments live in the calling cage's memory; in a gs-forked
    // cage its pointers are shifted by the cage's logical offset.
    let args = unsafe {
        &mut *(sc_convert_ptr_to_host(_clone_arg, _clone_arg_cageid) as *mut CloneArgStruct)
    };
    let isthread = args.flags & (CLONE_VM as u64) != 0; //CLONE_VM is set for threads, not for forked processes

    if (isthread) {
        if let Err(error) = unsafe { validate_clone_tls(&*current_context_stack(), args) } {
            eprintln!("[lind-mpk] {}", error);
            return -EINVAL;
        }
        //thread like semantics
        //Rawposix only respects CLONE_VM. Other flags are ignored.
        //Forwarded flags are
        //CLONE_SETTLS: Use the caller-provided TLS for the child guest context
        //CLONE_PARENT_SETTID: Store TID at parent_tid
        //CLONE_CHILD_SETTID: Store TID at child_tid
        //CLONE_CHILD_CLEARTID: Clear TID and futex wake at child_tid on thread exit

        let parent_tid_ptr = sc_convert_ptr_to_host(args.parent_tid, _clone_arg_cageid);
        let child_tid_ptr = sc_convert_ptr_to_host(args.child_tid, _clone_arg_cageid);
        let set_parent_tid = (args.flags & (CLONE_PARENT_SETTID as u64)) != 0;
        let set_child_tid = (args.flags & (CLONE_CHILD_SETTID as u64)) != 0;
        let clear_child_tid = (args.flags & (CLONE_CHILD_CLEARTID as u64)) != 0;

        //Ignored/set flags are ()
        //CLONE_IO: The IO scheduler is out of scope for Lind.
        //CLONE_FILES: not yet supported, needs to be implemented in Rawposix/fdtables
        //CLONE_FS: not yet supported, needs to be implemented in Rawposix/fdtables
        //CLONE_THREAD: always set for threads
        //CLONE_SIGHAND: not yet supported
        //CLONE_SYSVSEM: not yet supported
        args.flags |=
            ((CLONE_THREAD | CLONE_FILES | CLONE_FS | CLONE_SIGHAND | CLONE_SYSVSEM) as u64);

        //Ignored/cleared flags are (Most of these are simply out of scope as they are Linux specific, not POSIX)
        //CLONE_CLEAR_SIGHAND: not supported, could be implemented in Rawposix. PKRU is being reset on Linux signal delivery, so we need to provide a shim.
        //CLONE_DETACHED: not supported, historical
        //CLONE_INTO_CGROUP: not supported,
        //CLONE_NEWCGROUP: not supported
        //CLONE_NEWIPC: not supported
        //CLONE_NEWNET: not supported
        //CLONE_NEWNS: not supported
        //CLONE_NEWPID: not supported
        //CLONE_NEWUSER: not supported
        //CLONE_NEWUTS: not supported
        //CLONE_PARENT: not supported
        //CLONE_PIDFD: not supported
        //CLONE_PTRACE: not supported
        //CLONE_STOPPED: not supported
        //CLONE_UNTRACED: not supported
        //CLONE_VFORK: not supported
        args.flags &= !((CLONE_CLEAR_SIGHAND
            | CLONE_DETACHED
            | CLONE_INTO_CGROUP
            | CLONE_NEWCGROUP
            | CLONE_NEWIPC
            | CLONE_NEWNET
            | CLONE_NEWNS
            | CLONE_NEWPID
            | CLONE_NEWUSER
            | CLONE_NEWUTS
            | CLONE_PARENT
            | CLONE_PIDFD
            | CLONE_PTRACE
            | CLONE_UNTRACED
            | CLONE_VFORK) as u64);
        args.pidfd = 0;

        //still unsupported flags?
        if (args.flags
            & !((CLONE_VM
                | CLONE_SETTLS
                | CLONE_THREAD
                | CLONE_FILES
                | CLONE_FS
                | CLONE_SIGHAND
                | CLONE_SYSVSEM
                | CLONE_PARENT_SETTID
                | CLONE_CHILD_SETTID
                | CLONE_CHILD_CLEARTID) as u64))
            != 0
        {
            panic!("mpk_clone: unsupported clone flags: {:#x}", args.flags);
            return -EINVAL;
        }

        //do signal initialization for the new thread
        let cage = get_cage(_parent_cageid).expect("mpk_clone: cage not found");
        if let Some(mpk_info) = mpk_running_cage(_parent_cageid) {
            let launch_sender =
                match crate::lind_mpk::host_rseq::prepare_thread(|launch: CloneThreadLaunch| {
                    let _ = mpk_clone_thread_entry(launch);
                }) {
                    Ok(sender) => sender,
                    Err(error) => {
                        eprintln!("[lind-mpk] mpk_clone: failed to prepare host thread: {error}");
                        return -libc::EAGAIN;
                    }
                };
            let next_tid = new_tid;

            let parent_tid = current_tid();
            let (_, parent_threads) = mpk_info.running()
                .expect("mpk_clone: parent cage stopped running");
            let parent_thread_info = parent_threads
                .read()
                .get(&parent_tid)
                .map(|thread| Arc::clone(&thread.thread_info))
                .expect("mpk_clone: parent thread is not registered");
            let registered_cage_ids = parent_thread_info.cage_ids.lock().unwrap().clone();
            let jump_buffer_addr = jump_buffer as usize;
            let old_stack_base = parent_thread_info.supervisor_stack_base;
            let stack_size = parent_thread_info.supervisor_stack_size;
            let parent_pointer_guard = current_pointer_guard();
            // The sandbox offset of a GS-forked cage; the thread shares it.
            let parent_gs_base: usize;
            unsafe {
                asm!("rdgsbase {}", out(reg) parent_gs_base, options(nostack, preserves_flags));
            }

            if stack_size == 0 || parent_thread_info.gs_data.is_null() {
                panic!("mpk_clone: parent thread has no supervisor context");
                return -EINVAL;
            }

            let (new_context_pages, context_pages_size, new_gs_data) =
                match allocate_context_pages() {
                    Ok(pages) => pages,
                    Err(error) => {
                        panic!("mpk_clone: {error}");
                        return -EINVAL;
                    }
                };
            let new_stack_base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    stack_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if new_stack_base == libc::MAP_FAILED {
                unsafe { libc::munmap(new_context_pages as *mut c_void, context_pages_size) };
                panic!("mpk_clone: failed to duplicate thread context");
                return -EINVAL;
            }

            // In a GS-forked cage the thread runs on a real TLS and arena stack.
            let mut clone_args = *args;
            match gs_fork::prepare_thread(
                _parent_cageid,
                args.tls as usize,
                args.stack_size as usize,
            ) {
                Ok(Some(gs_thread)) => {
                    clone_args.tls = gs_thread.fs_base as u64;
                    clone_args.stack = gs_thread.stack_lo as u64;
                    clone_args.stack_size = gs_thread.stack_size as u64;
                }
                Ok(None) => {}
                Err(error) => {
                    unsafe {
                        libc::munmap(new_stack_base, stack_size);
                        libc::munmap(new_context_pages as *mut c_void, context_pages_size);
                    }
                    eprintln!("[lind-mpk] mpk_clone: {error:#}");
                    return -libc::EAGAIN;
                }
            }

            let new_stack_base_addr = new_stack_base as usize;

            unsafe {
                std::ptr::copy_nonoverlapping(parent_thread_info.gs_data, new_gs_data, 1);
                std::ptr::copy_nonoverlapping(
                    (parent_thread_info.supervisor_stack_base as u64 + CAGE_STACK_GUARD as u64)
                        as *const u8,
                    (new_stack_base as u64 + CAGE_STACK_GUARD as u64) as *mut u8,
                    (stack_size - CAGE_STACK_GUARD),
                );
                libc::mprotect(new_stack_base, CAGE_STACK_GUARD, libc::PROT_NONE);
            }

            let new_gs_data_addr = new_gs_data as usize;
            let clear_child_tid_addr = if clear_child_tid { child_tid_ptr } else { 0 };
            let thread_info = Arc::new(MpkThreadInfo {
                gs_data: new_gs_data_addr as *mut MPKSupervisorCtxStack,
                context_pages: new_context_pages,
                context_pages_size,
                supervisor_stack_base: new_stack_base as usize,
                supervisor_stack_size: stack_size,
                cage_ids: Mutex::new(std::collections::HashSet::new()),
                exit_stack: std::sync::atomic::AtomicUsize::new(0),
                child_tid: AtomicU64::new(clear_child_tid_addr),
            });

            // Fix up the top grate's return stack with the caller-provided stack.
            unsafe {
                prepare_clone_caller_context(&mut *thread_info.gs_data, &clone_args);
            }

            // Launch the prepared host thread on its normal Rust stack. It waits
            // for the parent's signal and TID bookkeeping before entering the cage.
            let (tid_sender, tid_receiver) = std::sync::mpsc::sync_channel(1);
            let (start_sender, start_receiver) = std::sync::mpsc::sync_channel(1);
            let guest_stack = (clone_args.stack as usize, clone_args.stack_size as usize);
            let launch = CloneThreadLaunch {
                tid_sender,
                start_receiver,
                new_gs_data_addr,
                new_stack_base_addr,
                jump_buffer_addr,
                old_stack_base,
                parent_pointer_guard,
                registered_cage_ids,
                thread_info,
                guest_stack,
                gs_base: parent_gs_base,
                child_result,
            };
            if launch_sender.send(launch).is_err() {
                eprintln!("[lind-mpk] mpk_clone: host thread exited before launch");
                return -libc::EAGAIN;
            }
            let child_os_tid = match tid_receiver.recv() {
                Ok(tid) => tid,
                Err(error) => {
                    eprintln!("[lind-mpk] mpk_clone: child thread did not report its tid: {error}");
                    return -libc::EAGAIN;
                }
            };
            lind_signal_init_native(
                _parent_cageid,
                Arc::new(AtomicU64::new(0)),
                next_tid as i32,
                false, /* this is not the main thread */
                true,  /* MPK installs the host SIGUSR2 handler */
            );
            cage.os_tid_map.insert(next_tid as i32, child_os_tid as i64);
            if set_parent_tid && parent_tid_ptr != 0 {
                unsafe {
                    *(parent_tid_ptr as *mut i32) = next_tid as i32;
                }
            }
            if set_child_tid && child_tid_ptr != 0 {
                unsafe {
                    *(child_tid_ptr as *mut i32) = next_tid as i32;
                }
            }
            if start_sender.send(()).is_err() {
                cage.epoch_handler.remove(&(next_tid as i32));
                cage.os_tid_map.remove(&(next_tid as i32));
                eprintln!("[lind-mpk] mpk_clone: host thread exited before entering the cage");
                return -libc::EAGAIN;
            }

            return next_tid as i32;
        } else {
            panic!("mpk_clone: cage {} has no MPK cage state", _parent_cageid);
        }
    } else {
        //fork like semantics
        #[cfg(not(feature = "mpk-process-fork"))]
        {
            return gs_fork::gs_fork(
                _parent_cageid,
                _child_cageid_hint,
                jump_buffer,
                new_tid,
                child_result,
                match copier {
                    Some(copier) => copier,
                    None => {
                        eprintln!("[lind-mpk] fork has no Vmmap copier");
                        return -libc::EINVAL;
                    }
                },
            );
        }
        #[cfg(feature = "mpk-process-fork")]
        {
            // ── 1. Perform Runtime setup ───────────────────────────────
            let child_cageid = _child_cageid_hint; //Where does _child_cageid_hint come from?

            // Resolve the global LindCageManager (set by init_mpk before first execute).
            let lind_manager = LIND_MANAGER
                .get()
                .expect("mpk_clone: LIND_MANAGER not set – call init_mpk first");

            // // new cage created, increment the cage counter
            lind_manager.increment();

            // Notify threei of the cage runtime type
            threei::set_cage_runtime(child_cageid, threei_const::RUNTIME_TYPE_MPK);

            // Fork inherits signal dispositions. Apply this to the child cage
            // before fork so the child process sees it in its inherited snapshot.
            if let (Some(parent_cage), Some(child_cage)) =
                (get_cage(_parent_cageid), get_cage(child_cageid))
            {
                child_cage.signalhandler.clear();
                for entry in parent_cage.signalhandler.iter() {
                    child_cage
                        .signalhandler
                        .insert(*entry.key(), *entry.value());
                }
                child_cage.sigset.store(
                    parent_cage.sigset.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
            }

            let parent_memory_region = {
                let parent_mpk = mpk_running_cage(_parent_cageid)
                    .expect("mpk_clone: parent cage has no MPK cage state");
                let (image, _) = parent_mpk.running()
                    .expect("mpk_clone: parent cage stopped running");
                (image.memory_base as usize, image.memory_size)
            };

            // ── 2. Create a SOCK_SEQPACKET socketpair for syscall forwarding ──────────
            //
            // parent_fd: owned by the parent's worker thread  (recv requests, send responses)
            // child_fd:  owned by the child process           (send requests, recv responses)
            let mut fds: [c_int; 2] = [-1, -1];
            let rc = unsafe {
                libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr())
            };
            assert!(
                rc == 0,
                "mpk_clone: socketpair failed: {}",
                std::io::Error::last_os_error()
            );
            let parent_fd = fds[0];
            let child_fd = fds[1];

            // The child's context stack starts as a copy of the parent's, taken
            // right before fork (no locks may be held across fork).
            let context_stack = current_context_stack();
            let context_stack_snapshot = unsafe { std::ptr::read(context_stack) };
            let context_stack_alias_pages = context_stack_aliases(context_stack);

            // ── 4. Fork the OS process ────────────────────────────────────────────────
            get_cage(child_cageid)
                .expect("forked cage disappeared before MPK entry")
                .finish_initialization();
            let pid = unsafe { libc::fork() };
            assert!(
                pid >= 0,
                "mpk_clone: fork failed: {}",
                std::io::Error::last_os_error()
            );

            if pid > 0 {
                // ════════════════════════════════════════════════════════════════════
                // PARENT PROCESS
                // ════════════════════════════════════════════════════════════════════

                // Parent does not need the child-side fd.
                unsafe { libc::close(child_fd) };

                // Install the child cage's MPK cage state with the child process PID.
                // The child cage was created earlier (before this fork handler was called).
                if let Some(child_cage) = get_cage(child_cageid) {
                    let parent_cage = get_cage(_parent_cageid).expect("parent cage not found");
                    if let Some(parent_mpk) = mpk_running_cage(_parent_cageid) {
                        let (parent_image, _) = parent_mpk.running()
                            .expect("mpk_clone: parent cage stopped running");
                        let child_image = MpkImage { pid, pkru: 0, ..parent_image };
                        // duplicate the child cage's vmmap so the parent can translate
                        // addresses when dispatching syscalls from the child via the socket.
                        if !parent_image.memory_base.is_null() {
                            let child_vmmap = parent_cage.vmmap.read().clone();
                            *child_cage.vmmap.write() = child_vmmap;
                        }

                        if let Err(error) = crate::lind_mpk::RuntimeInfo::insert_forked_mpk_cage(
                            child_cageid,
                            child_image,
                        ) {
                            eprintln!("[lind-mpk] failed to register forked cage: {error:#}");
                            unsafe { libc::kill(pid, libc::SIGKILL) };
                            return -libc::EBUSY;
                        }
                        child_cage
                            .runtime_type
                            .store(threei_const::RUNTIME_TYPE_MPK, Ordering::Release);
                    }
                } else {
                    panic!(
                        "mpk fork: no cage found with id {} (child_cageid)",
                        child_cageid
                    );
                }

                // Spawn a dedicated handler thread.  It blocks on recv (no polling)
                // and dispatches every syscall from the child cage through threei.
                let parent_tid = current_tid();
                let parent_registered_cages =
                    {
                        mpk_running_cage(_parent_cageid)
                            .and_then(|mpk_info| {
                                let (_, threads) = mpk_info.running()?;
                                let result = threads.read().get(&parent_tid).map(|thread| {
                                    thread.thread_info.cage_ids.lock().unwrap().clone()
                                });
                                result
                            })
                            .unwrap_or_default()
                    };

                thread::spawn(move || {
                    //this tid is used to identify the os thread in the parent process.
                    //This is easier than using the child process's pid because the helper thread always outlives the child process.
                    // let helper_tid = current_tid();

                    // initialize the signal for the main thread of forked cage
                    lind_signal_init_native(
                        child_cageid,
                        Arc::new(AtomicU64::new(0)),
                        new_tid as i32, //this is the first thread of the new cage
                        true,           /* this is the main thread */
                        true,           /* MPK installs the host SIGUSR2 handler */
                    );
                    // For forked cages, the logical main thread runs in the child
                    // process, so map its initial thread to the child's PID/TID.
                    if let Some(cage) = get_cage(child_cageid) {
                        cage.os_tid_map.insert(new_tid as i32, pid as i64);
                    }

                    let thread_info = match setup_supervisor_stack(child_cageid, pid) {
                        Ok(info) => Arc::new(info),
                        Err(error) => {
                            eprintln!(
                                "[lind-mpk] parent worker thread: setup_supervisor_stack failed for child cage {}: {}",
                                child_cageid, error
                            );
                            return;
                        }
                    };

                    let mut registered_cage_ids = parent_registered_cages;
                    registered_cage_ids.insert(child_cageid);

                    for cage_id in &registered_cage_ids {
                        let mut cage_info = MpkCageThreadInfo {
                            thread_info: Arc::clone(&thread_info),
                            grate_cage_id: *cage_id,
                            stack_addr: std::sync::atomic::AtomicUsize::new(0), //not needed, the worker thread does not enter the cage
                            stack_base: 0,
                            stack_size: 0,
                            fs_base: 0,
                            dtv: std::ptr::null_mut(),
                            dtv_size: 0,
                        };
                        cage_info.thread_info.register_cage(*cage_id);

                        if get_cage(*cage_id).is_some() {
                            if let Some(mpk_info) = mpk_running_cage(*cage_id) {
                                let (image, threads) = mpk_info.running()
                                    .expect("mpk_clone: cage stopped running");
                                if *cage_id != child_cageid {
                                    // The helper thread can enter parent-side cages while proxying
                                    // syscalls, so prepare stack/TLS for those contexts.
                                    if let Err(error) = cage_info.allocate_grate_stack() {
                                        eprintln!(
                                            "[lind-mpk] parent worker thread: stack allocation failed for cage {}: {}",
                                            cage_id, error
                                        );
                                        return;
                                    }
                                    if let Err(error) = cage_info.initialize_grate_tls(&image) {
                                        eprintln!(
                                            "[lind-mpk] parent worker thread: TLS initialization failed for cage {}: {}",
                                            cage_id, error
                                        );
                                        return;
                                    }
                                    mpk_debug(format!(
                                        "allocated grate stack for cage {}",
                                        cage_id
                                    ));
                                }
                                threads.write().insert(pid, cage_info);
                            } else {
                                eprintln!(
                                    "[lind-mpk] parent worker thread: cage {} has no MPK cage state",
                                    cage_id
                                );
                                return;
                            }
                        } else {
                            eprintln!(
                                "[lind-mpk] parent worker thread: cage {} not found",
                                cage_id
                            );
                            return;
                        }
                    }

                    loop {
                        let mut msg = SyscallMsg {
                            msg_kind: 0,
                            syscall_num: 0,
                            syscall_name: 0,
                            self_cageid: 0,
                            target_cageid: 0,
                            arg1: 0,
                            arg1_cageid: 0,
                            arg2: 0,
                            arg2_cageid: 0,
                            arg3: 0,
                            arg3_cageid: 0,
                            arg4: 0,
                            arg4_cageid: 0,
                            arg5: 0,
                            arg5_cageid: 0,
                            arg6: 0,
                            arg6_cageid: 0,
                        };

                        // Block until the child sends a syscall request.
                        let n = unsafe {
                            libc::recv(
                                parent_fd,
                                &mut msg as *mut SyscallMsg as *mut libc::c_void,
                                size_of::<SyscallMsg>(),
                                0, // blocking – no MSG_DONTWAIT
                            )
                        };

                        if n <= 0 {
                            // Child closed its socket end (process exited).  Worker exits.
                            break;
                        }

                        let resp = if msg.msg_kind == MSG_KIND_FETCH_PENDING_SIGNAL {
                            SyscallResp {
                                resp_kind: RESP_KIND_FETCH_PENDING_SIGNAL,
                                retval: helper_take_pending_signal(child_cageid) as i64,
                                execute_on_client: 0,
                            }
                        } else {
                            // arch_prctl and set_tid_address must execute in the
                            // originating client thread because they mutate
                            // thread-local process state.
                            if msg.syscall_num == libc::SYS_arch_prctl as u64
                                || msg.syscall_num == libc::SYS_set_tid_address as u64
                            {
                                SyscallResp {
                                    resp_kind: RESP_KIND_SYSCALL,
                                    retval: 0,
                                    execute_on_client: 1,
                                }
                            } else {
                                // Forward the syscall to threei on behalf of the child cage.
                                let retval = threei::make_syscall(
                                    child_cageid,
                                    msg.syscall_num,
                                    msg.syscall_name,
                                    msg.target_cageid,
                                    msg.arg1,
                                    msg.arg1_cageid,
                                    msg.arg2,
                                    msg.arg2_cageid,
                                    msg.arg3,
                                    msg.arg3_cageid,
                                    msg.arg4,
                                    msg.arg4_cageid,
                                    msg.arg5,
                                    msg.arg5_cageid,
                                    msg.arg6,
                                    msg.arg6_cageid,
                                );
                                // Scheduling point of the forked cage's thread:
                                // retire it if the call committed it to exit
                                // (the child process waits to be killed).
                                retire_pending_exit(None);
                                let execute_on_client =
                                    if msg.syscall_num == SIGACTION_SYSCALL as u64 {
                                        1
                                    } else {
                                        0
                                    };
                                SyscallResp {
                                    resp_kind: RESP_KIND_SYSCALL,
                                    retval,
                                    execute_on_client,
                                }
                            }
                        };

                        unsafe {
                            libc::send(
                                parent_fd,
                                &resp as *const SyscallResp as *const libc::c_void,
                                size_of::<SyscallResp>(),
                                0,
                            )
                        };
                    }

                    unsafe { libc::close(parent_fd) };
                });

                // Return the child cage id to the parent.
                child_cageid as i32
            } else {
                // ════════════════════════════════════════════════════════════════════
                // CHILD PROCESS
                // ════════════════════════════════════════════════════════════════════

                // Child does not need the parent-side fd.
                unsafe { libc::close(parent_fd) }; // Publish the socket fd so child_syscall_handler can find it.
                CHILD_SOCKET_FD.store(child_fd, Ordering::Release);
                CHILD_ACTIVE_CAGEID.store(child_cageid, Ordering::Release);
                let _ = CHILD_MEMORY_REGION.set(parent_memory_region);
                install_child_sigusr2_handler();

                // The context-stack page and its guest aliases are shared mappings
                // and therefore still shared with the parent; make them private.
                if let Err(error) = unsafe {
                    privatize_context_stack_after_fork(
                        context_stack,
                        &context_stack_snapshot,
                        &context_stack_alias_pages,
                    )
                } {
                    panic!("mpk fork: {error}");
                }

                // Re-register the syscall interposition handlers in the child so that
                // all subsequent syscalls from inside the dlmopen namespace are
                // forwarded through the socket to the parent's worker thread. The
                // glibc trampolines read them from the (now private) context stack;
                // the process-wide default covers threads created later.
                if !NO_INTERPOSE.load(Ordering::Acquire) {
                    let handlers = InterposeHandlers {
                        handler: Some(child_syscall_handler),
                        make_threei_call: Some(child_make_threei_call_handler),
                    };
                    set_interpose_handlers(handlers);
                    unsafe { (*context_stack).set_interpose_handlers(handlers) };
                }

                // Update the active context to reflect the new child cage id.
                update_active_cage_context(child_cageid, _parent_cageid);

                // Resume the guest syscall entry like the GS-fork child instead
                // of returning through the clone handler frames, which would
                // return the parent's result.
                set_guest_fork_result(child_result);
                unsafe { longjmp(jump_buffer.cast(), 1) }
            }
        }
    }
}

/// Retires the calling thread of `exiting_cageid` with `exit_status`, the
/// completion of Lind-IF `TerminateThread` at its scheduling point.
///
/// Switches to the thread's exit stack where one is set up, so that the
/// supervisor stack can be released, then completes the exit there. Does not
/// return.
fn mpk_exit_thread(exiting_cageid: u64, exit_status: u64) -> i32 {
    #[cfg(target_arch = "x86_64")]
    {
        if let Some(mpk_info) = mpk_running_cage(exiting_cageid) {
            let mut cage_tid = 0;
            let (image, threads) = mpk_info.running()
                .expect("mpk_exit: cage stopped running");
            let cage_pid = image.pid;
            if cage_pid != 0 {
                cage_tid = unsafe { (*current_context_stack()).os_tid as libc::pid_t };
            } else {
                cage_tid = current_tid();
            }

            let exit_stack = threads
                .read()
                .get(&cage_tid)
                .map(|entry| entry.thread_info.exit_stack.load(Ordering::Acquire))
                .unwrap_or(0);

            if exit_stack != 0 {
                drop(threads);
                return unsafe { call_mpk_exit_on_stack(exit_stack, exit_status, exiting_cageid) };
            }
        }
    }

    mpk_exit_syscall_entry_inner(exit_status, exiting_cageid)
}

#[cfg(target_arch = "x86_64")]
unsafe fn call_mpk_exit_on_stack(stack_top: usize, exit_status: u64, exiting_cageid: u64) -> i32 {
    let aligned_stack = stack_top & !0xf;
    let handler = mpk_exit_syscall_entry_inner as usize;
    let ret: i32;
    unsafe {
        asm!(
            "mov %rsp, %r15",
            "mov {new_rsp}, %rsp",
            "call *{handler}",
            "mov %r15, %rsp",
            new_rsp = in(reg) aligned_stack,
            handler = in(reg) handler,
            in("rdi") exit_status,
            in("rsi") exiting_cageid,
            lateout("eax") ret,
            lateout("r15") _,
            clobber_abi("C"),
            options(att_syntax),
        );
    }
    ret
}

/// Releases the MPK runtime state of `cage_id` once its last thread exited
/// (Lind-IF TerminateCage): kills the host process of a forked cage, or closes
/// the cage's dlmopen namespace and unmaps its memory.
pub(super) fn release_cage_runtime(cage_id: u64, image: Option<MpkImage>) {
    let Some(image) = image else {
        return;
    };
    let cage_pid = image.pid;
    let my_pid = unsafe { libc::getpid() };
    mpk_debug(format!(
        "mpk_terminate_cage: cage {} cage_pid={}, my_pid={}",
        cage_id, cage_pid, my_pid
    ));

    if cage_pid != 0 {
        // If the cage has a non-zero PID and it's different from our own,
        // kill that process (it's a forked child)
        assert!(
            cage_pid != my_pid,
            "mpk_terminate_cage: Cannot kill self (cage_pid={}, my_pid={})",
            cage_pid,
            my_pid
        );
        mpk_debug(format!(
            "mpk_terminate_cage: killing child process {}",
            cage_pid
        ));
        unsafe {
            libc::kill(cage_pid, libc::SIGKILL);
        }
    } else {
        // Close the dlmopen handles for this cage's isolated namespace
        mpk_debug("mpk_terminate_cage: closing dlmopen handles");
        unsafe {
            if !image.loader_libc_handle.is_null() {
                libc::dlclose(image.loader_libc_handle);
            }
            if !image.loader_cage_handle.is_null() {
                libc::dlclose(image.loader_cage_handle);
            }
        }
        // Unmap the cage's 4 GB virtual address space.
        if !image.memory_base.is_null() && image.memory_size > 0 {
            mpk_debug("mpk_terminate_cage: unmapping cage memory region");
            gs_fork::release_cage_memory(cage_id, image.memory_base as usize);
        }
        // The terminated cage retains its thread resources separately.
    }
}

extern "C" fn mpk_exit_syscall_entry_inner(exit_status: u64, exiting_cageid: u64) -> i32 {
    mpk_debug(format!(
        "mpk_exit: cage {} exiting with status {}",
        exiting_cageid, exit_status
    ));

    // Keep the cage through TerminateCage so its terminated state retains the
    // thread resources until they can be handed to the reaper.
    let mpk_info = mpk_running_cage(exiting_cageid);
    if let Some(cage) = get_cage(exiting_cageid) {
        let thread = {
            mpk_info.as_ref().and_then(|mpk_info| {
                let (image, _) = mpk_info.running()?;
                Some(if image.pid != 0 {
                    // Retrieve the thread ID from MPKSupervisorCtxStack, we cant use gettid() directly.
                    unsafe { (*current_context_stack()).os_tid as libc::pid_t }
                } else {
                    // Forget the guest stack recorded for this thread of
                    // a cage running in this process.
                    let cage_tid = current_tid();
                    gs_fork::forget_guest_stack(cage_tid);
                    cage_tid
                })
            })
        };

        if let Some(cage_tid) = thread {
            let lind_tid = cage
                .os_tid_map
                .iter()
                .find(|entry| *entry.value() == cage_tid as i64)
                .map(|entry| *entry.key())
                .expect("mpk_exit: current OS thread is not registered in os_tid_map");
            let handoff = PENDING_HANDOFF.with(|pending| pending.borrow_mut().take());
            let mut manager_status = Some(exit_status as i32);
            let is_last = if let Some(handoff) = handoff {
                // Cross-runtime exec: release the MPK state of the cage as
                // TerminateCage would, then Core hands the cage to the next
                // runtime instead of retiring it.
                if let Err(error) = lind_if::LindRuntime::terminate_cage(
                    &super::lind_if::MpkRuntime,
                    exiting_cageid,
                ) {
                    eprintln!("[lind-mpk] cage {exiting_cageid} release for exec failed: {error:?}");
                }
                // The next runtime's threads are spawned from this thread
                // and inherit its GS base, which belongs to this image.
                gs_fork::set_gs_base(0);
                manager_status = match handoff(lind_tid as lind_if::ThreadId) {
                    lind_if::ExecHandoffResult::HandedOff => None,
                    lind_if::ExecHandoffResult::Exited(code) => Some(code),
                };
                true
            } else {
                // Core completes the thread exit; for the last thread it releases
                // the cage's runtime state (release_cage_runtime via
                // TerminateCage) and finalizes the cage.
                lind_if::core().thread_exited(exiting_cageid, lind_tid as lind_if::ThreadId)
            };
            mpk_debug(format!(
                "mpk_exit: cage {} is_last_thread: {}",
                exiting_cageid, is_last
            ));
            if is_last {
                if let Some(thread_info) = mpk_info.as_ref().and_then(|cage| cage.supervisor(cage_tid)) {
                    crate::lind_mpk::RuntimeInfo::queue_thread_info_for_reap(
                        current_tid(),
                        thread_info,
                    );
                }
                // Decrement the cage counter, unless another runtime took
                // the cage over.
                if let (Some(lind_manager), Some(status)) = (LIND_MANAGER.get(), manager_status) {
                    // Boot owns process-wide teardown, even when an MPK
                    // thread is the last guest thread across all runtimes.
                    lind_manager.cage_exited(status);
                }
            } else {
                if let Some(mpk_info) = mpk_info.as_ref() {
                    let thread_info = mpk_info
                        .threads()
                        .expect("mpk_exit: cage has no thread map")
                        .write()
                        .remove(&cage_tid)
                        .map(|cage_thread_info| Arc::clone(&cage_thread_info.thread_info));

                    if let Some(thread_info) = thread_info {
                        let clear_tid_addr = thread_info.child_tid.swap(0, Ordering::SeqCst);
                        if clear_tid_addr != 0 {
                            unsafe {
                                let atomic_tid = clear_tid_addr as *const AtomicI32;
                                (*atomic_tid).store(0, Ordering::Release);
                                //TODO: can we do this in rawposix?
                                libc::syscall(
                                    libc::SYS_futex,
                                    clear_tid_addr,
                                    libc::FUTEX_WAKE,
                                    1,
                                    std::ptr::null::<libc::c_void>(),
                                    std::ptr::null::<libc::c_void>(),
                                    0,
                                );
                            }
                        }

                        let cage_ids = thread_info.cage_ids.lock().unwrap().clone();
                        for cage_id in cage_ids {
                            if cage_id == exiting_cageid {
                                continue;
                            }
                            if let Some(mpk_info) = mpk_running_cage(cage_id) {
                                if let Some(threads) = mpk_info.threads() {
                                    threads.write().remove(&cage_tid);
                                }
                                //log the removal of the thread info for this cage
                                mpk_debug(format!(
                                    "mpk_exit: removed thread info for tid={} from cage {}",
                                    cage_tid, cage_id
                                ));
                                drop(mpk_info);
                            }
                        }

                        // We are still executing on this OS thread's supervisor stack, which
                        // `thread_info` owns. Hand the last reference to the reaper thread so
                        // it is only dropped (and the stack unmapped) once this OS thread has
                        // actually exited.
                        crate::lind_mpk::RuntimeInfo::queue_thread_info_for_reap(
                            cage_tid,
                            thread_info,
                        );
                    } else {
                        mpk_debug(format!(
                            "mpk_exit: no thread info found for cage {}",
                            exiting_cageid
                        ));
                    }
                }
            }
        } else {
            mpk_debug(format!(
                "mpk_exit: cage {} has no MPK cage state",
                exiting_cageid
            ));
        }
    } else {
        mpk_debug(format!("mpk_exit: cage {} not found", exiting_cageid));
    }

    mpk_debug(format!(
        "mpk_exit: cage {} cleanup complete, exiting (exit, not exit_group) with status {}",
        exiting_cageid, exit_status
    ));
    drop(mpk_info);

    //Here the thread is terminated. (exit does not return in this implementation)
    //it is assumed that there are no references to rust objects stored on the supervisor stack at this point.
    unsafe {
        libc::syscall(libc::SYS_exit, exit_status); // One test expects lind to exit with the cages exit code
    }

    0 //dummy
}

pub extern "C" fn mpk_set_return_stack_syscall_entry(
    _cageid: u64,
    stack_ptr: u64,
    _stack_ptr_cageid: u64,
    _arg2: u64,
    _arg2_cageid: u64,
    _arg3: u64,
    _arg3_cageid: u64,
    _arg4: u64,
    _arg4_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i32 {
    //here we are in the supervisor
    //the MPK context stack looks like this
    // |--------------------|
    // | ......             |
    // |--------------------|
    // | context n-1        |
    // |--------------------|
    // | context n          |
    // |--------------------|

    // context n is the context (rsp, pkru) of the grate that called us.
    // => we need to modify rsp in context n - 1

    //assembly read gsbase
    let gsbase: u64;
    unsafe {
        asm!(
            "rdgsbase {0}",
            out(reg) gsbase,
            options(nostack, preserves_flags)
        );
    }

    if (gsbase == 0) {
        panic!("mpk_set_return_stack_syscall_entry: gsbase is not set");
    }

    0
}

pub extern "C" fn mpk_make_threei_call_wrapper(
    self_cageid: u64, // is required to get the cage instance
    syscall_num: u64,
    syscall_name: u64, // syscall name pointer in the calling Wasm instance
    target_cageid: u64,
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
    // Unlike Wasm, native pointers do not need translation by the guest
    // wrapper. Strip its translation flag before Core uses the cage ID;
    // Core's normal address translation still handles relocated cages.
    const GRATE_MEMORY_FLAG: u64 = 1u64 << 63;
    let cage_id = |id| if id == UNUSED_ID { id } else { id & !GRATE_MEMORY_FLAG };
    let retval = with_guest_fork_return(|| {
        let retval = threei::make_syscall(
            self_cageid,
            syscall_num,
            syscall_name,
            target_cageid,
            arg1,
            cage_id(arg1_cageid),
            arg2,
            cage_id(arg2_cageid),
            arg3,
            cage_id(arg3_cageid),
            arg4,
            cage_id(arg4_cageid),
            arg5,
            cage_id(arg5_cageid),
            arg6,
            cage_id(arg6_cageid),
        );
        //TODO: This should check all cages for which we can handle signals in this OS thread, not just self_cageid
        if !exit_pending(self_cageid) {
            crate::lind_mpk::signals::handle_signal(self_cageid, None);
        }
        retval
    });
    // Scheduling point: the call returned through 3i to this cage.
    retire_pending_exit(Some(self_cageid));
    retval
}
