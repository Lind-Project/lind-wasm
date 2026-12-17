//! Real-library checks for LFI's Rust/C ABI, exported symbols, core and Linux
//! object lifecycles, sandbox memory operations, and error reporting.

#![cfg(feature = "lfi")]

use lind_runtimes::lind_lfi::*;
use std::{
    ffi::CStr,
    mem::{align_of, offset_of, size_of},
    ptr,
};

unsafe extern "C" {
    fn lind_lfi_abi(count: *mut usize) -> *const usize;
    fn lind_lfi_linux_symbols() -> usize;
}

fn options() -> LFIOptions {
    let pagesize = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    assert!(pagesize > 0, "failed to query host page size");
    LFIOptions {
        pagesize: pagesize as usize,
        boxsize: 1usize << 32,
        no_aslr: true,
        no_init_sigaltstack: true,
        ..Default::default()
    }
}

fn linux_options() -> LFILinuxOptions {
    LFILinuxOptions {
        stacksize: 2 * 1024 * 1024,
        ..Default::default()
    }
}

fn diagnostic() -> String {
    unsafe {
        let message = lfi_errmsg();
        let message = if message.is_null() {
            "no LFI error description".into()
        } else {
            CStr::from_ptr(message).to_string_lossy()
        };
        format!("LFI error {}: {message}", lfi_errno())
    }
}

struct Core(*mut LFIEngine);
impl Drop for Core {
    fn drop(&mut self) {
        unsafe { lfi_free(self.0) }
    }
}
struct Linux(*mut LFILinuxEngine);
impl Drop for Linux {
    fn drop(&mut self) {
        unsafe { lfi_linux_free(self.0) }
    }
}
struct Proc(*mut LFILinuxProc);
impl Drop for Proc {
    fn drop(&mut self) {
        unsafe { lfi_proc_free(self.0) }
    }
}
struct Context(*mut LFIContext);
impl Drop for Context {
    fn drop(&mut self) {
        unsafe { lfi_ctx_free(self.0) }
    }
}
struct Sandbox(*mut LFIBox);
impl Drop for Sandbox {
    fn drop(&mut self) {
        unsafe { lfi_box_free(self.0) }
    }
}

/// Compare public struct layouts with the configured C headers and require
/// every Linux API symbol to link from the selected archive.
#[test]
fn public_abi_and_all_linux_symbols_match() {
    macro_rules! layout {
        ($type:ty, $($field:tt),+ $(,)?) => {
            [size_of::<$type>(), align_of::<$type>(), $(offset_of!($type, $field)),+]
        };
    }
    let expected = [
        layout!(
            LFIOptions,
            pagesize,
            boxsize,
            verbose,
            stores_only,
            no_verify,
            allow_wx,
            no_aslr,
            no_init_sigaltstack,
            ctxreg_rtcalls
        )
        .as_slice(),
        layout!(
            LFILinuxOptions,
            stacksize,
            verbose,
            perf,
            exit_unknown_syscalls,
            sys_passthrough,
            debug,
            brk_control,
            brk_size
        )
        .as_slice(),
        layout!(LFIBoxInfo, base, size, min, max, max_exec).as_slice(),
        layout!(LFIMapInfo, prot, flags, fd, offset).as_slice(),
        layout!(LFIInvokeInfo, ctx, targetfn, r#box, gs_base).as_slice(),
        layout!(
            LFIRegs, host_sp, retaddr, pkey, rsp, rax, rcx, rdx, rbx, rbp, rsi, rdi, r8, r9, r10,
            r11, r12, r13, r14, r15, fcw, mxcsr, host_fcw, host_mxcsr, _pad, xmm
        )
        .as_slice(),
    ]
    .concat();
    unsafe {
        let mut count = 0;
        let actual = lind_lfi_abi(&mut count);
        assert_eq!(std::slice::from_raw_parts(actual, count), expected);
        assert_eq!(lind_lfi_linux_symbols(), 25);
    }
}

/// Create a Linux process and context, then verify handle associations,
/// register access, sandbox bounds, mapping queries, copies and protections.
#[test]
fn linux_process_context_and_memory_lifecycle() {
    unsafe {
        let opts = options();
        let engine = lfi_new(opts, 1);
        assert!(!engine.is_null(), "{}", diagnostic());
        let core = Core(engine);
        let returned = lfi_opts(core.0);
        assert_eq!(returned.pagesize, opts.pagesize);
        assert_eq!(returned.boxsize, opts.boxsize);
        assert!(returned.no_aslr);
        assert!(!returned.no_verify);

        let engine = lfi_linux_new(core.0, linux_options());
        assert!(!engine.is_null(), "lfi_linux_new failed: {}", diagnostic());
        let linux = Linux(engine);
        let process = lfi_proc_new(linux.0);
        assert!(!process.is_null(), "lfi_proc_new failed: {}", diagnostic());
        let process = Proc(process);
        let sandbox = lfi_proc_box(process.0);
        assert!(!sandbox.is_null());
        assert_eq!(lfi_box_engine(sandbox), core.0);
        assert_eq!(lfi_box_data(sandbox), process.0.cast());
        assert!(!lfi_proc_exited(process.0, ptr::null_mut()));
        lfi_linux_detach_thread(process.0);
        lfi_linux_detach_thread(process.0);

        let mut data = 42u64;
        let userdata = ptr::from_mut(&mut data).cast();
        let context = lfi_ctx_new(sandbox, userdata);
        assert!(!context.is_null(), "lfi_ctx_new failed: {}", diagnostic());
        let context = Context(context);
        assert_eq!(lfi_ctx_data(context.0), userdata);
        assert_eq!(lfi_ctx_box(context.0), sandbox);
        let regs = lfi_ctx_regs(context.0);
        assert!(!regs.is_null());
        (*regs).rax = 123;
        assert_eq!((*lfi_ctx_regs(context.0)).rax, 123);
        lfi_ctx_set_tp(context.0, 0x1234);
        assert_eq!(lfi_ctx_get_tp(context.0), 0x1234);

        let page = lfi_box_mapany(
            sandbox,
            opts.pagesize,
            LFI_PROT_READ | LFI_PROT_WRITE,
            LFI_MAP_PRIVATE | LFI_MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(page, usize::MAX, "{}", diagnostic());
        assert!(lfi_box_ptrvalid(sandbox, page));
        assert!(lfi_box_bufvalid(sandbox, page, opts.pagesize));
        let info = lfi_box_info(sandbox);
        assert_eq!(info.size, opts.boxsize);
        assert!(!lfi_box_ptrvalid(sandbox, info.max));
        assert!(!lfi_box_bufvalid(sandbox, info.max - 1, 2));
        assert_eq!(lfi_box_p2l(sandbox, lfi_box_l2p(sandbox, page)), page);

        let input = b"hello LFI\0";
        assert_eq!(
            lfi_box_copyto(sandbox, page, input.as_ptr().cast(), input.len()),
            page
        );
        assert_eq!(lfi_box_strnlen(sandbox, page, input.len()), input.len() - 1);
        let mut output = [0u8; 10];
        assert_eq!(
            lfi_box_copyfm(sandbox, output.as_mut_ptr().cast(), page, output.len()),
            output.as_mut_ptr().cast()
        );
        assert_eq!(&output, input);
        let mut mapping = LFIMapInfo::default();
        assert!(lfi_box_mquery(sandbox, page, &mut mapping));
        assert_eq!(mapping.prot, LFI_PROT_READ | LFI_PROT_WRITE);
        assert_eq!(
            mapping.flags & (LFI_MAP_PRIVATE | LFI_MAP_ANONYMOUS),
            LFI_MAP_PRIVATE | LFI_MAP_ANONYMOUS
        );
        assert_eq!(mapping.fd, -1);
        assert_eq!(mapping.offset, 0);
        assert!(lfi_box_copyto_checked(
            sandbox,
            page,
            input.as_ptr().cast(),
            input.len()
        ));
        assert_eq!(
            lfi_box_mprotect(sandbox, page, opts.pagesize, LFI_PROT_READ),
            0,
            "{}",
            diagnostic()
        );
        assert!(!lfi_box_copyto_checked(
            sandbox,
            page,
            input.as_ptr().cast(),
            input.len()
        ));
        assert_eq!(
            lfi_box_munmap(sandbox, page, opts.pagesize),
            0,
            "{}",
            diagnostic()
        );
        assert!(!lfi_box_mquery(sandbox, page, &mut mapping));
    }
}

#[test]
fn core_box_and_syscall_context_can_be_duplicated() {
    unsafe {
        let opts = options();
        let engine = Core(lfi_new(opts, 1));
        assert!(!engine.0.is_null(), "{}", diagnostic());
        let parent = Sandbox(lfi_box_new(engine.0));
        assert!(!parent.0.is_null(), "{}", diagnostic());
        let page = lfi_box_mapany(
            parent.0,
            opts.pagesize,
            LFI_PROT_READ | LFI_PROT_WRITE,
            LFI_MAP_PRIVATE | LFI_MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(page, usize::MAX, "{}", diagnostic());
        *(page as *mut u8) = 42;
        let parent_ctx = Context(lfi_ctx_new(parent.0, ptr::null_mut()));
        assert!(!parent_ctx.0.is_null(), "{}", diagnostic());
        let parent_base = lfi_box_info(parent.0).base;
        (*lfi_ctx_regs(parent_ctx.0)).rsp = page as u64;
        (*lfi_ctx_regs(parent_ctx.0)).r11 = page as u64;
        lfi_ctx_set_tp(parent_ctx.0, page as u64);

        let candidate = lfi_box_new(engine.0);
        assert!(!candidate.is_null(), "{}", diagnostic());
        let destination = lfi_box_info(candidate).base;
        lfi_box_free(candidate);
        let child = Sandbox(lfi_box_duplicate(parent.0, destination));
        assert!(!child.0.is_null(), "{}", diagnostic());
        let child_page = destination + (page - parent_base);
        assert_eq!(*(child_page as *const u8), 42);
        *(child_page as *mut u8) = 17;
        assert_eq!(*(page as *const u8), 42);

        let child_ctx = Context(lfi_ctx_duplicate(parent_ctx.0, child.0));
        assert!(!child_ctx.0.is_null(), "{}", diagnostic());
        assert_eq!((*lfi_ctx_regs(child_ctx.0)).rsp, child_page as u64);
        assert_eq!((*lfi_ctx_regs(child_ctx.0)).r11, child_page as u64);
        assert_eq!(lfi_ctx_get_tp(child_ctx.0), child_page as u64);
        let mut code = 123;
        assert!(!lfi_ctx_resume(child_ctx.0, &mut code));
        assert_eq!(code, 123);
    }
}

/// A zero page size must reject engine creation with an unsupported-option
/// error and a diagnostic identifying the invalid page size.
#[test]
fn invalid_options_report_library_error() {
    unsafe {
        let invalid = LFIOptions {
            pagesize: 0,
            ..options()
        };
        let engine = lfi_new(invalid, 0);
        if !engine.is_null() {
            lfi_free(engine);
            panic!("lfi_new unexpectedly accepted a zero page size");
        }
        assert_eq!(lfi_errno(), LFI_ERR_UNSUPPORTED);
        let message = lfi_errmsg();
        assert!(!message.is_null());
        assert!(
            CStr::from_ptr(message)
                .to_bytes()
                .windows(9)
                .any(|s| s == b"page size")
        );
    }
}

/// In an isolated process, repeated global initialization retains one engine
/// and freeing it clears the global pointer; repeated free is harmless.
#[test]
fn global_library_lifecycle() {
    const CHILD: &str = "LIND_LFI_GLOBAL_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "global_library_lifecycle", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .expect("failed to launch isolated global-library test");
        assert!(status.success(), "global-library child failed: {status}");
        return;
    }
    struct Global;
    impl Drop for Global {
        fn drop(&mut self) {
            unsafe { lfi_linux_lib_free() }
        }
    }
    unsafe {
        assert!(lfi_linux_lib_engine().is_null());
        assert!(
            lfi_linux_lib_init(options(), linux_options()),
            "{}",
            diagnostic()
        );
        let guard = Global;
        let engine = lfi_linux_lib_engine();
        assert!(!engine.is_null());
        assert!(
            lfi_linux_lib_init(options(), linux_options()),
            "{}",
            diagnostic()
        );
        assert_eq!(lfi_linux_lib_engine(), engine);
        drop(guard);
        assert!(lfi_linux_lib_engine().is_null());
        lfi_linux_lib_free();
    }
}
