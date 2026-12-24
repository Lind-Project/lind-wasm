//! Raw Linux x86-64 bindings to LFI's `lfi_linux.h`, `lfi_core.h` and
//! `lfi_arch.h`. Enable `lfi` and configure the matching external archive and
//! headers as described in the testing guide.
//! The `lind_if` submodule implements the initial-image LFI runtime.
//!
//! # Safety
//!
//! All calls retain the C API's ownership, synchronization and pointer
//! requirements. Handles must be live and from the same engine. Free contexts
//! before their box/process, processes before their Linux engine, and Linux
//! engines before the underlying core engine. A process owns its box;
//! `lfi_linux_free` does not own its core engine. Detach lazily attached host
//! threads before process teardown and do not reuse detached context pointers.
//! Global-library teardown must not race with users of that engine.
//!
//! Loader buffers must remain valid for the call; remap buffers must also be
//! page aligned and their executable segments are moved, not copied. File
//! descriptors remain caller-owned. Thread creation requires a loaded image
//! and valid C strings/argv/envp (envp is null terminated). Callbacks must use
//! the C ABI and never unwind across it. Register changes and execution must
//! preserve LFI sandbox invariants. Verification bypass and syscall passthrough
//! are unsafe even when the pointers are valid.
//!
//! Internal structures, direct TLS variables and the C `LFI_INVOKE` macro
//! are deliberately not bound. `lfi_set_invoke_info` accesses invocation TLS
//! through C; typed trampoline invocation goes through the ABI-specific
//! `lind_lfi_invoke6` wrapper in `invoke.c`. The library allocation/setjmp helpers require a loaded sandbox
//! exporting the expected functions, not merely an allocated box.

#![allow(non_camel_case_types)]

pub mod lind_if;
pub use lind_if::LfiRuntime;

use libc::{c_char, c_int, c_void, off_t};

pub type lfiptr = usize;

#[repr(C)]
pub struct LFIEngine {
    _private: [u8; 0],
}
#[repr(C)]
pub struct LFIBox {
    _private: [u8; 0],
}
#[repr(C)]
pub struct LFIContext {
    _private: [u8; 0],
}
#[repr(C)]
pub struct LFILinuxEngine {
    _private: [u8; 0],
}
#[repr(C)]
pub struct LFILinuxProc {
    _private: [u8; 0],
}
#[repr(C)]
pub struct LFILinuxThread {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LFIOptions {
    pub pagesize: usize,
    pub boxsize: usize,
    pub verbose: bool,
    pub stores_only: bool,
    pub no_verify: bool,
    pub allow_wx: bool,
    pub no_aslr: bool,
    pub no_init_sigaltstack: bool,
    pub ctxreg_rtcalls: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LFILinuxOptions {
    pub stacksize: usize,
    pub verbose: bool,
    pub perf: bool,
    pub exit_unknown_syscalls: bool,
    pub sys_passthrough: bool,
    pub debug: bool,
    pub brk_control: bool,
    pub brk_size: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LFIBoxInfo {
    pub base: usize,
    pub size: usize,
    pub min: lfiptr,
    pub max: lfiptr,
    pub max_exec: lfiptr,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LFIMapInfo {
    pub prot: c_int,
    pub flags: c_int,
    pub fd: c_int,
    pub offset: off_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LFIInvokeInfo {
    pub ctx: *mut *mut LFIContext,
    pub targetfn: lfiptr,
    pub r#box: *mut LFIBox,
    pub gs_base: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LFIRegs {
    pub host_sp: u64,
    pub retaddr: u64,
    pub pkey: u64,
    pub rsp: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub fcw: u16,
    pub mxcsr: u32,
    pub host_fcw: u16,
    pub host_mxcsr: u32,
    pub _pad: u64,
    pub xmm: [u64; 32],
}

pub const LFI_PROT_NONE: c_int = 0;
pub const LFI_PROT_READ: c_int = 1;
pub const LFI_PROT_WRITE: c_int = 2;
pub const LFI_PROT_EXEC: c_int = 4;
pub const LFI_PROT_BTI: c_int = 16;
pub const LFI_MAP_SHARED: c_int = 1;
pub const LFI_MAP_PRIVATE: c_int = 2;
pub const LFI_MAP_FIXED: c_int = 16;
pub const LFI_MAP_ANONYMOUS: c_int = 32;
pub const LFI_MAP_EXECUTABLE: c_int = 0x1000;
pub const LFI_MAP_RESERVE: c_int = 0x2000;
pub const LFI_MAP_PINNED: c_int = 0x4000;
pub const LFI_ERR_NONE: c_int = 0;
pub const LFI_ERR_ALLOC: c_int = 1;
pub const LFI_ERR_BOXMAP: c_int = 2;
pub const LFI_ERR_RESERVE: c_int = 3;
pub const LFI_ERR_MMAP: c_int = 4;
pub const LFI_ERR_SIGALTSTACK: c_int = 5;
pub const LFI_ERR_PKU: c_int = 6;
pub const LFI_ERR_UNSUPPORTED: c_int = 7;

pub type LFISysHandler = Option<unsafe extern "C" fn(*mut LFIContext)>;
pub type LFICloneCallback = Option<unsafe extern "C" fn(*mut LFIBox) -> *mut LFIContext>;
pub type LFIThreadCleanup = Option<unsafe extern "C" fn(*mut c_void)>;
pub type LFISetjmpCallback = Option<unsafe extern "C" fn(*mut c_void, c_int)>;

unsafe extern "C" {
    pub fn lfi_linux_new(engine: *mut LFIEngine, opts: LFILinuxOptions) -> *mut LFILinuxEngine;
    pub fn lfi_linux_lib_init(opts: LFIOptions, linux_opts: LFILinuxOptions) -> bool;
    pub fn lfi_linux_lib_engine() -> *mut LFILinuxEngine;
    pub fn lfi_linux_lib_free();
    pub fn lfi_linux_free(engine: *mut LFILinuxEngine);
    pub fn lfi_proc_new(engine: *mut LFILinuxEngine) -> *mut LFILinuxProc;
    pub fn lfi_proc_box(proc: *mut LFILinuxProc) -> *mut LFIBox;
    pub fn lfi_proc_load(
        proc: *mut LFILinuxProc,
        prog: *const u8,
        prog_size: usize,
        prog_path: *const c_char,
    ) -> bool;
    pub fn lfi_proc_load_fd(proc: *mut LFILinuxProc, fd: c_int, prog_path: *const c_char) -> bool;
    pub fn lfi_proc_load_remap(
        proc: *mut LFILinuxProc,
        prog: *const u8,
        prog_size: usize,
        prog_path: *const c_char,
    ) -> bool;
    pub fn lfi_proc_load_file(proc: *mut LFILinuxProc, prog_path: *const c_char) -> bool;
    pub fn lfi_proc_sym(proc: *mut LFILinuxProc, symname: *const c_char) -> u64;
    pub fn lfi_proc_exited(proc: *mut LFILinuxProc, code: *mut c_int) -> bool;
    pub fn lfi_proc_free(proc: *mut LFILinuxProc);
    pub fn lfi_thread_new(
        proc: *mut LFILinuxProc,
        argc: c_int,
        argv: *mut *const c_char,
        envp: *mut *const c_char,
    ) -> *mut LFILinuxThread;
    pub fn lfi_thread_run(thread: *mut LFILinuxThread) -> c_int;
    pub fn lfi_thread_free(thread: *mut LFILinuxThread);
    pub fn lfi_thread_ctxp(thread: *mut LFILinuxThread) -> *mut *mut LFIContext;
    pub fn lfi_linux_init_clone(main_thread: *mut LFILinuxThread);
    pub fn lfi_linux_detach_thread(proc: *mut LFILinuxProc);
    pub fn lfi_lib_malloc(
        r#box: *mut LFIBox,
        ctxp: *mut *mut LFIContext,
        size: usize,
    ) -> *mut c_void;
    pub fn lfi_lib_realloc(
        r#box: *mut LFIBox,
        ctxp: *mut *mut LFIContext,
        old: *mut c_void,
        size: usize,
    ) -> *mut c_void;
    pub fn lfi_lib_calloc(
        r#box: *mut LFIBox,
        ctxp: *mut *mut LFIContext,
        count: usize,
        size: usize,
    ) -> *mut c_void;
    pub fn lfi_lib_free(r#box: *mut LFIBox, ctxp: *mut *mut LFIContext, p: *mut c_void);
    pub fn lfi_lib_setjmp(
        r#box: *mut LFIBox,
        ctxp: *mut *mut LFIContext,
        env: *mut c_void,
        host_env: *mut c_void,
        callback: LFISetjmpCallback,
    );

    pub fn lfi_new(opts: LFIOptions, nsandboxes: usize) -> *mut LFIEngine;
    pub fn lfi_free(engine: *mut LFIEngine);
    pub fn lfi_sys_handler(engine: *mut LFIEngine, handler: LFISysHandler);
    pub fn lfi_opts(engine: *mut LFIEngine) -> LFIOptions;
    pub fn lfi_box_new(engine: *mut LFIEngine) -> *mut LFIBox;
    pub fn lfi_box_duplicate(r#box: *mut LFIBox, new_offset: usize) -> *mut LFIBox;
    pub fn lfi_box_duplicate_into(source: *mut LFIBox, dest: *mut LFIBox) -> bool;
    pub fn lfi_box_duplicate_state_into(source: *mut LFIBox, dest: *mut LFIBox, memfd: c_int) -> bool;
    pub fn lfi_box_duplicate_mapping(
        source: *mut LFIBox,
        dest: *mut LFIBox,
        address: lfiptr,
        length: usize,
        memfd: c_int,
    ) -> bool;
    pub fn lfi_box_engine(r#box: *mut LFIBox) -> *mut LFIEngine;
    pub fn lfi_box_setdata(r#box: *mut LFIBox, data: *mut c_void);
    pub fn lfi_box_data(r#box: *mut LFIBox) -> *mut c_void;
    pub fn lfi_box_info(r#box: *mut LFIBox) -> LFIBoxInfo;
    pub fn lfi_box_mapat(
        r#box: *mut LFIBox,
        addr: lfiptr,
        size: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: off_t,
    ) -> lfiptr;
    pub fn lfi_box_mapat_noreplace(
        r#box: *mut LFIBox,
        addr: lfiptr,
        size: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: off_t,
    ) -> lfiptr;
    pub fn lfi_box_mapat_unpinned(
        r#box: *mut LFIBox,
        addr: lfiptr,
        size: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: off_t,
    ) -> lfiptr;
    pub fn lfi_box_mapat_register(
        r#box: *mut LFIBox,
        addr: lfiptr,
        size: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: off_t,
    ) -> lfiptr;
    pub fn lfi_box_mapany(
        r#box: *mut LFIBox,
        size: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: off_t,
    ) -> lfiptr;
    pub fn lfi_box_mapany_noverify(
        r#box: *mut LFIBox,
        size: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: off_t,
    ) -> lfiptr;
    pub fn lfi_box_munmap(r#box: *mut LFIBox, addr: lfiptr, size: usize) -> c_int;
    pub fn lfi_box_munmap_unpinned(r#box: *mut LFIBox, addr: lfiptr, size: usize) -> c_int;
    pub fn lfi_box_mprotect(r#box: *mut LFIBox, addr: lfiptr, size: usize, prot: c_int) -> c_int;
    pub fn lfi_box_mprotect_noverify(
        r#box: *mut LFIBox,
        addr: lfiptr,
        size: usize,
        prot: c_int,
    ) -> c_int;
    pub fn lfi_box_mprotect_mapped(
        r#box: *mut LFIBox,
        addr: lfiptr,
        size: usize,
        prot: c_int,
    ) -> c_int;
    pub fn lfi_box_mquery(r#box: *mut LFIBox, addr: lfiptr, info: *mut LFIMapInfo) -> bool;
    pub fn lfi_box_ptrvalid(r#box: *mut LFIBox, addr: lfiptr) -> bool;
    pub fn lfi_box_bufvalid(r#box: *mut LFIBox, addr: lfiptr, size: usize) -> bool;
    pub fn lfi_box_strnlen(r#box: *mut LFIBox, addr: lfiptr, max: usize) -> usize;
    pub fn lfi_box_copyfm(
        r#box: *mut LFIBox,
        dst: *mut c_void,
        src: lfiptr,
        size: usize,
    ) -> *mut c_void;
    pub fn lfi_box_copyfm_checked(
        r#box: *mut LFIBox,
        dst: *mut c_void,
        src: lfiptr,
        size: usize,
    ) -> bool;
    pub fn lfi_box_copyto(
        r#box: *mut LFIBox,
        dst: lfiptr,
        src: *const c_void,
        size: usize,
    ) -> lfiptr;
    pub fn lfi_box_copyto_checked(
        r#box: *mut LFIBox,
        dst: lfiptr,
        src: *const c_void,
        size: usize,
    ) -> bool;
    pub fn lfi_box_l2p(r#box: *mut LFIBox, ptr: lfiptr) -> usize;
    pub fn lfi_box_p2l(r#box: *mut LFIBox, ptr: usize) -> usize;
    pub fn lfi_box_cbinit(r#box: *mut LFIBox) -> bool;
    pub fn lfi_box_register_cb(r#box: *mut LFIBox, function: *mut c_void) -> *mut c_void;
    pub fn lfi_box_register_cb_struct(r#box: *mut LFIBox, function: *mut c_void) -> *mut c_void;
    pub fn lfi_box_unregister_cb(r#box: *mut LFIBox, function: *mut c_void);
    pub fn lfi_ctx_abort_cb(ctx: *mut LFIContext);
    pub fn lfi_ctx_abort_cb_status(ctx: *mut LFIContext) -> bool;
    pub fn lfi_box_free(r#box: *mut LFIBox);
    pub fn lfi_ctx_new(r#box: *mut LFIBox, data: *mut c_void) -> *mut LFIContext;
    pub fn lfi_ctx_duplicate(ctx: *mut LFIContext, r#box: *mut LFIBox) -> *mut LFIContext;
    pub fn lfi_ctx_data(ctx: *mut LFIContext) -> *mut c_void;
    pub fn lfi_ctx_run(ctx: *mut LFIContext, entry: usize) -> c_int;
    pub fn lfi_ctx_resume(ctx: *mut LFIContext, code: *mut c_int) -> bool;
    pub fn lfi_ctx_free(ctx: *mut LFIContext);
    pub fn lfi_ctx_regs(ctx: *mut LFIContext) -> *mut LFIRegs;
    pub fn lfi_ctx_get_tp(ctx: *mut LFIContext) -> u64;
    pub fn lfi_ctx_set_tp(ctx: *mut LFIContext, tp: u64);
    pub fn lfi_ctx_regs_init(ctx: *mut LFIContext);
    pub fn lfi_ctx_regs_relink_ctxreg(ctx: *mut LFIContext);
    pub fn lfi_ctx_exit(ctx: *mut LFIContext, code: c_int);
    pub fn lfi_ctx_box(ctx: *mut LFIContext) -> *mut LFIBox;
    pub fn lfi_box_init_ret(r#box: *mut LFIBox) -> bool;
    pub fn lfi_box_register_ret(r#box: *mut LFIBox, retaddr: lfiptr);
    pub fn lfi_set_clone_cb(engine: *mut LFIEngine, callback: LFICloneCallback);
    pub fn lfi_set_thread_cleanup(callback: LFIThreadCleanup, data: *mut c_void) -> bool;
    pub fn lfi_thread_cleanup_data() -> *mut c_void;
    pub fn lfi_cur_ctx() -> *mut LFIContext;
    pub fn lfi_errno() -> c_int;
    pub fn lfi_errmsg() -> *const c_char;
    pub fn lfi_set_invoke_info(ctx: *mut *mut LFIContext, targetfn: lfiptr, r#box: *mut LFIBox);
    pub fn lfi_trampoline_struct();
    pub fn lfi_clone(r#box: *mut LFIBox, ctxp: *mut *mut LFIContext);
    /// Lind's typed six-register `LFI_INVOKE` wrapper (`invoke.c`). It
    /// restores the caller's invocation TLS before returning.
    pub fn lind_lfi_invoke6(
        r#box: *mut LFIBox,
        ctxp: *mut *mut LFIContext,
        targetfn: lfiptr,
        args: *const u64,
    ) -> i64;
}
