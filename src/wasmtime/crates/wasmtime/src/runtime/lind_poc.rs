//! lind-wasm: position-oblivious `fork` (no Asyncify, no pointer patching).
//!
//! With `Config::lind_fork_safe`, compiled code keeps the native wasm stack
//! free of absolute addresses at every call site:
//!
//! * `vmctx` lives in the pinned register (`r15`), never in memory;
//! * no `vmctx`- or stack-derived pointer is live across a call (checked by
//!   Cranelift's `lind_poc_check`);
//! * frame-pointer links are self-relative (`caller_fp - fp`);
//! * calls that may reach the host clobber every register, so no wasm state
//!   is held in callee-saved registers by host frames;
//! * exception-table contexts are a constant 0.
//!
//! The wasm part of the stack between the host entry trampoline and the
//! wasm frame that called the `fork` import can therefore be copied verbatim
//! to a different address. The child resumes at the return address of that
//! import call with only the reserved registers chosen afresh: `rsp`, `rbp`,
//! `r15` (child `vmctx`) and `rax` (the import's return value). This is the
//! "position-oblivious code" property from DeCl (Yedidia et al., OSDI '25,
//! section 5.2). See `docs/internal/decl-poc-fork.md` in lind-wasm.
//!
//! Assumption: no host frames between wasm frames, i.e. a single activation
//! (`fork` from within a host-to-wasm callback such as a signal handler is
//! rejected).

use crate::prelude::*;
use crate::runtime::func::invoke_wasm_and_catch_traps;
use crate::runtime::vm::VMStoreContext;
use crate::{AsContextMut, Caller, OnCalledAction, StoreContextMut, Val};
use core::fmt;
use core::ptr::NonNull;
use wasmtime_environ::{HostPtr, PtrSize};

/// The error a host import returns to unwind the current wasm activation to
/// its entry after a position-oblivious process operation (e.g. `exit`) has
/// done its host-side work. The store's `on_called` callback then finishes
/// the operation, and the entry call reports success.
#[derive(Debug)]
pub struct LindPocUnwind;

impl fmt::Display for LindPocUnwind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("lind: unwinding wasm activation (position-oblivious process operation)")
    }
}

impl core::error::Error for LindPocUnwind {}

/// Is `err` the `LindPocUnwind` marker?
pub fn is_lind_poc_unwind(err: &crate::Error) -> bool {
    err.downcast_ref::<LindPocUnwind>().is_some()
}

/// A verbatim copy of the wasm part of the native stack at a `fork` import
/// call, plus the frame geometry needed to resume it elsewhere.
///
/// All positions are offsets from the copied region's base, so nothing in
/// here depends on where the parent's stack was.
#[derive(Clone, Debug)]
pub struct LindForkStack {
    /// Bytes of `[S, entry_sp)`, where `S` is the import caller's stack
    /// pointer at the call and `entry_sp` the host entry trampoline's.
    bytes: Vec<u8>,
    /// Return address of the import call (shared code, same in the child).
    ret_pc: usize,
    /// The caller's stack pointer right after the import returns, minus `S`
    /// (the callee-popped stack-argument size; the caller's next instruction
    /// reclaims it with `sub rsp, N`).
    rsp_off: usize,
    /// The caller's frame pointer minus `S`.
    rbp_off: usize,
    /// `entry_fp - entry_sp` of the parent's entry trampoline frame. The
    /// child's entry frame must have the same geometry, because the oldest
    /// wasm frame's (self-relative) link points `entry_fp - its fp` up.
    entry_d: usize,
}

impl LindForkStack {
    /// Size of the copied stack region in bytes.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }
}

/// Decode the callee-pop reclaim `sub $N, %rsp` that Cranelift emits right
/// after a call whose callee pops `N` bytes of stack arguments.
fn reclaim_size_at(pc: usize) -> usize {
    // SAFETY: `pc` is the return address into compiled, mapped and
    // executable (readable) wasm code; we read at most 7 bytes of it.
    let b = unsafe { core::slice::from_raw_parts(pc as *const u8, 7) };
    match b {
        // REX.W 83 /5 ib: sub rsp, imm8
        [0x48, 0x83, 0xec, n, ..] => usize::from(*n),
        // REX.W 81 /5 id: sub rsp, imm32
        [0x48, 0x81, 0xec, a, b2, c, d] => {
            usize::try_from(u32::from_le_bytes([*a, *b2, *c, *d])).unwrap()
        }
        _ => 0,
    }
}

impl<T> Caller<'_, T> {
    /// lind-wasm: capture the wasm stack for a position-oblivious `fork`.
    ///
    /// Must be called from a host import invoked directly by fork-safe wasm
    /// code, with no other wasm activation (host-to-wasm callback) on the
    /// stack.
    pub fn lind_poc_capture_fork_stack(&mut self) -> Result<LindForkStack> {
        if !self.engine().tunables().lind_fork_safe {
            bail!("lind: position-oblivious fork requires `lind_fork_safe` code");
        }
        if !cfg!(target_arch = "x86_64") {
            bail!("lind: position-oblivious fork is only implemented for x86_64");
        }
        // Exactly one activation: no host frames between wasm frames.
        let single = crate::runtime::vm::tls::with(|s| match s {
            Some(s) => s.prev().is_null(),
            None => false,
        });
        if !single {
            bail!(
                "lind: fork with host frames between wasm frames (e.g. from a signal handler) \
                 is not supported with position-oblivious code"
            );
        }

        let vmsc = self.store.0.vm_store_context();
        // SAFETY: we are in a host call made from wasm on this thread, so the
        // store context's exit/entry fields describe live frames.
        let (tramp_fp, ret_pc, entry_sp, entry_fp) = unsafe {
            (
                *vmsc.last_wasm_exit_trampoline_fp.get(),
                *vmsc.last_wasm_exit_pc.get(),
                *vmsc.last_wasm_entry_sp.get(),
                *vmsc.last_wasm_entry_fp.get(),
            )
        };
        if tramp_fp == 0 || entry_sp == 0 || entry_fp <= entry_sp {
            bail!("lind: fork not called from wasm");
        }
        // SAFETY: `tramp_fp` is the live wasm-to-host trampoline frame.
        let caller_fp = unsafe { VMStoreContext::wasm_exit_fp_from_trampoline_fp(tramp_fp) };
        let s = tramp_fp + 16; // caller SP at the call: above saved fp + return address
        let entry_d = entry_fp - entry_sp;
        if !(s < caller_fp && caller_fp < entry_sp)
            || s % 16 != 0
            || entry_d % 16 != 0
            || entry_d < 16
        {
            bail!(
                "lind: unexpected stack geometry for fork \
                 (S={s:#x} caller_fp={caller_fp:#x} entry_sp={entry_sp:#x} entry_fp={entry_fp:#x})"
            );
        }
        let rsp_off = reclaim_size_at(ret_pc);
        // SAFETY: `[s, entry_sp)` is this thread's live stack, holding the
        // wasm frames of the current activation.
        let bytes = unsafe { core::slice::from_raw_parts(s as *const u8, entry_sp - s) }.to_vec();
        Ok(LindForkStack {
            bytes,
            ret_pc,
            rsp_off,
            rbp_off: caller_fp - s,
            entry_d,
        })
    }
}

/// Argument block for `lind_poc_resume_trampoline`; field offsets are
/// hard-coded in the assembly below (checked by `const` asserts).
#[repr(C)]
struct ResumeCtx {
    vmstore: usize,      // 0
    src: usize,          // 8
    size: usize,         // 16
    entry_d: usize,      // 24
    rsp_off: usize,      // 32
    rbp_off: usize,      // 40
    ret_pc: usize,       // 48
    vmctx: usize,        // 56
    retval: usize,       // 64
    saved: [usize; 5],   // 72: rbx r12 r13 r14 r15
    off_entry_sp: usize, // 112
    off_entry_fp: usize, // 120
    off_trap: usize,     // 128
}

const _: () = {
    assert!(core::mem::offset_of!(ResumeCtx, vmstore) == 0);
    assert!(core::mem::offset_of!(ResumeCtx, src) == 8);
    assert!(core::mem::offset_of!(ResumeCtx, size) == 16);
    assert!(core::mem::offset_of!(ResumeCtx, entry_d) == 24);
    assert!(core::mem::offset_of!(ResumeCtx, rsp_off) == 32);
    assert!(core::mem::offset_of!(ResumeCtx, rbp_off) == 40);
    assert!(core::mem::offset_of!(ResumeCtx, ret_pc) == 48);
    assert!(core::mem::offset_of!(ResumeCtx, vmctx) == 56);
    assert!(core::mem::offset_of!(ResumeCtx, retval) == 64);
    assert!(core::mem::offset_of!(ResumeCtx, saved) == 72);
    assert!(core::mem::offset_of!(ResumeCtx, off_entry_sp) == 112);
    assert!(core::mem::offset_of!(ResumeCtx, off_entry_fp) == 120);
    assert!(core::mem::offset_of!(ResumeCtx, off_trap) == 128);
};

#[cfg(target_arch = "x86_64")]
unsafe extern "C" {
    /// Enter a copied wasm stack. Returns 0 when the activation is unwound
    /// to it (trap, or `LindPocUnwind`); it never returns normally, because
    /// a lind cage's `_start` never returns (it ends with the exit syscall).
    fn lind_poc_resume_trampoline(ctx: *mut ResumeCtx) -> u8;
}

// The child-side entry frame. It plays the role of the host-to-wasm entry
// trampoline: it records itself as the activation's entry (fp/sp/trap
// handler) in the `VMStoreContext`, with the same `entry_fp - entry_sp`
// geometry as the parent's entry trampoline, keeps the host's callee-saved
// registers off-stack (in `ResumeCtx`), copies the stack image right below
// `entry_sp`, and jumps into it. Traps and `LindPocUnwind` resume at label
// 2 with `rsp = entry_sp`, `rbp = entry_fp`.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl lind_poc_resume_trampoline",
    ".type lind_poc_resume_trampoline,@function",
    "lind_poc_resume_trampoline:",
    "push rbp",
    "mov rbp, rsp",
    "mov [rdi + 72], rbx",
    "mov [rdi + 80], r12",
    "mov [rdi + 88], r13",
    "mov [rdi + 96], r14",
    "mov [rdi + 104], r15",
    // ctx pointer at entry_fp - 8 (inside [entry_sp, entry_fp), which wasm
    // never writes; still in the red zone until rsp drops below it).
    "mov [rbp - 8], rdi",
    "mov rax, rbp",
    "sub rax, [rdi + 24]", // rax = entry_sp = entry_fp - entry_d
    "mov rcx, [rdi]",      // VMStoreContext
    "mov rdx, [rdi + 120]",
    "mov [rcx + rdx], rbp", // last_wasm_entry_fp
    "mov rdx, [rdi + 112]",
    "mov [rcx + rdx], rax", // last_wasm_entry_sp
    "lea r8, [rip + 2f]",
    "mov rdx, [rdi + 128]",
    "mov [rcx + rdx], r8", // last_wasm_entry_trap_handler
    // Allocate and copy the image to [entry_sp - size, entry_sp).
    "mov rsp, rax",
    "sub rsp, [rdi + 16]",
    "mov r8, rdi",
    "mov rsi, [r8 + 8]",
    "mov rcx, [r8 + 16]",
    "mov rdi, rsp",
    "cld",
    "rep movsb",
    // Reserved registers only: rbp, r15 (vmctx), rax (return value), rsp.
    "mov rbp, rsp",
    "add rbp, [r8 + 40]",
    "mov r15, [r8 + 56]",
    "mov rax, [r8 + 64]",
    "mov r11, [r8 + 48]",
    "add rsp, [r8 + 32]",
    "jmp r11",
    // Unwound to the entry: restore host state and report "no result".
    "2:",
    "mov rdi, [rbp - 8]",
    "mov rbx, [rdi + 72]",
    "mov r12, [rdi + 80]",
    "mov r13, [rdi + 88]",
    "mov r14, [rdi + 96]",
    "mov r15, [rdi + 104]",
    "xor eax, eax",
    "mov rsp, rbp",
    "pop rbp",
    "ret",
    ".size lind_poc_resume_trampoline, . - lind_poc_resume_trampoline",
);

/// lind-wasm: resume a forked child on `stack` in `store`, whose instance
/// (with `vmctx`) is a copy of the parent's (same module, copied memory and
/// globals). The child observes `retval` as the result of the `fork`
/// import call. Returns when the child's activation ends; like
/// `Func::call` this runs the store's `on_called` callback (e.g. exit).
///
/// # Safety
///
/// `vmctx` must be the `vmctx` of a live instance in `store`, of the same
/// module as the parent instance that `stack` was captured from.
pub unsafe fn lind_poc_resume_forked<T: 'static>(
    mut store: impl AsContextMut<Data = T>,
    vmctx: NonNull<core::ffi::c_void>,
    stack: &LindForkStack,
    retval: u64,
) -> Result<Option<i32>> {
    let mut store: StoreContextMut<'_, T> = store.as_context_mut();
    if !cfg!(target_arch = "x86_64") {
        bail!("lind: position-oblivious fork is only implemented for x86_64");
    }
    let mut ctx = ResumeCtx {
        vmstore: store.0.vm_store_context_ptr().as_ptr() as usize,
        src: stack.bytes.as_ptr() as usize,
        size: stack.bytes.len(),
        entry_d: stack.entry_d,
        rsp_off: stack.rsp_off,
        rbp_off: stack.rbp_off,
        ret_pc: stack.ret_pc,
        vmctx: vmctx.as_ptr() as usize,
        retval: usize::try_from(retval).unwrap(),
        saved: [0; 5],
        off_entry_sp: usize::from(HostPtr.vmstore_context_last_wasm_entry_sp()),
        off_entry_fp: usize::from(HostPtr.vmstore_context_last_wasm_entry_fp()),
        off_trap: usize::from(HostPtr.vmstore_context_last_wasm_entry_trap_handler()),
    };
    let result = invoke_wasm_and_catch_traps(&mut store, |_caller, _vm| {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: see this function's contract; `ctx` outlives the call.
        unsafe {
            lind_poc_resume_trampoline(&mut ctx) != 0
        }
        #[cfg(not(target_arch = "x86_64"))]
        unreachable!()
    });
    finish_on_called(&mut store, result)
}

/// Run the store's `on_called` callback after an activation ends, as
/// `Func::call` does, turning `LindPocUnwind` into success. Returns the
/// exit code reported by an `OnCalledAction::Finish`, if any.
pub(crate) fn finish_on_called<T: 'static>(
    store: &mut StoreContextMut<'_, T>,
    mut result: Result<()>,
) -> Result<Option<i32>> {
    let mut code = None;
    if let Some(callback) = store.0.on_called.take() {
        match callback(store) {
            Ok(OnCalledAction::Finish(ret)) => {
                if let Some(Val::I32(c)) = ret.get(0) {
                    code = Some(*c);
                }
                if let Err(e) = &result {
                    if is_lind_poc_unwind(e) {
                        result = Ok(());
                    }
                }
            }
            Ok(OnCalledAction::InvokeAgain) => {
                bail!("lind: Asyncify rewind requested in position-oblivious mode")
            }
            Ok(OnCalledAction::Trap(trap)) => {
                eprintln!("encounter a trap: {:?}", trap);
            }
            Err(err) => {
                eprintln!("encounter a error: {:?}", err);
            }
        }
    }
    result.map(|()| code)
}
