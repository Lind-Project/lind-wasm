use crate::lind_mpk::RuntimeInfo::{
    LIND_MPK_MAX_CONTEXTS, MPKSupervisorContext, MPKSupervisorCtxStack,
    MpkCageThreadInfo, MpkThreadInfo, allocate_context_pages, allocate_stack_in_vmmap,
    current_context_stack, current_ctx_stack, mpk_running_cage, prepare_bootstrap_tcb,
    replace_mpk_image, remove_mpk_cage, InitialMpkState, MpkCage, MpkImage,
};
use crate::lind_mpk::gs_fork::{
    CAGE_RESERVATION_SIZE, GS_FORK_ARENA_SIZE, record_guest_stack, release_cage_memory, set_gs_base,
};
use crate::lind_mpk::loader::{
    LoadedImagesInfo, ProcessAuxv, auxv, build_process_auxv, mpk_load_ldso_and_binary_with_info,
};
use crate::lind_mpk::syscalls::{
    LIND_MANAGER, NO_INTERPOSE, mpk_make_threei_call_wrapper, register_arch_prctl_syscall_handler,
    register_mmap_syscall_handler, register_set_tid_address_syscall_handler,
};
use anyhow::{Context, bail};
use cage::{VmmapBitWidth, get_cage, lind_signal_init_native};
use libc::{c_char, c_int, c_ulong, c_void};
use std::arch::asm;
use std::env;
use std::ffi::CStr;
use std::sync::atomic::{AtomicU64, Ordering};
use sysdefs::constants::fs_const::{MAP_RUNTIME, PAGESHIFT};
use sysdefs::constants::syscall_const::{CLONE3_SYSCALL, EXEC_SYSCALL, EXIT_SYSCALL, MMAP_SYSCALL};
use typemap::datatype_conversion::sc_convert_ptr_to_host;
use wasmtime_lind_multi_process::THREAD_START_ID;
/// Minimal reproduction of the `link_map` struct from `<link.h>`.
/// The libc crate does not expose this type, so we define only the fields we
/// actually need. The layout matches the glibc ABI on x86-64 Linux.
#[repr(C)]
struct LinkMap {
    l_addr: c_ulong,
    l_name: *const c_char,
    l_ld: *mut c_void,
    l_next: *mut LinkMap,
    l_prev: *mut LinkMap,
}

use crate::lind_mpk::trampoline::{
    grate_callback_trampoline, jmp_into_cage_prepared_gs_naked, register_mpk_handler_for_cage,
};
use std::sync::Arc;
use sysdefs::constants::lind_platform_const::{
    RAWPOSIX_CAGEID, UNUSED_ARG, UNUSED_ID, WASMTIME_CAGEID,
};
use threei::threei_const;
use wasmtime_lind_multi_process::CAGE_START_ID;
use wasmtime_lind_utils::LindCageManager;

// Import type aliases from RuntimeInfo module
use crate::lind_mpk::RuntimeInfo::{
    DlAllocateTlsF, InterposeHandlers, interpose_handlers, set_interpose_handlers,
};

// dlinfo request codes not yet exposed by the libc crate.
const RTLD_DI_LMID: c_int = 1;
const RTLD_DI_LINKMAP: c_int = 2;

// 4 GB virtual address space reserved for each cage with MAP_NORESERVE
// (no swap space is committed until pages are actually touched).
pub(super) use super::MPK_MEMORY_SIZE;
pub(crate) const MPK_HEAP_START_OFFSET: usize = 3 * 1024 * 1024 * 1024;
const MPK_MEMORY_ALIGNMENT: usize = 1024 * 1024 * 1024;

pub(super) fn register_stack_arena(cage_id: u64, base: usize) -> anyhow::Result<()> {
    let address = base.checked_add(MPK_MEMORY_SIZE)
        .ok_or_else(|| anyhow::anyhow!("MPK stack arena address overflow"))?;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | MAP_RUNTIME as i32;
    let result = threei::make_syscall(
        cage_id, MMAP_SYSCALL as u64, 0, cage_id,
        address as u64, cage_id,
        GS_FORK_ARENA_SIZE as u64, cage_id,
        libc::PROT_NONE as u64, cage_id,
        flags as u64, cage_id,
        u64::MAX, cage_id,
        0, cage_id,
    );
    if result < 0 {
        anyhow::bail!("registering MPK stack arena failed: errno {}", -result);
    }
    anyhow::ensure!(result as usize == address, "MPK stack arena mapped at unexpected address");
    Ok(())
}

/// Reserves `CAGE_RESERVATION_SIZE` bytes, 1 GiB aligned: `MPK_MEMORY_SIZE`
/// bytes of read/write cage memory followed by the `PROT_NONE` arena that
/// holds the stacks of GS-forked children (see `gs_fork`).
pub(super) fn mmap_aligned_cage_memory() -> anyhow::Result<*mut c_void> {
    let mapping_size = CAGE_RESERVATION_SIZE
        .checked_add(MPK_MEMORY_ALIGNMENT)
        .ok_or_else(|| anyhow::anyhow!("cage memory mapping size overflow"))?;
    let mapping = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            mapping_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if mapping == libc::MAP_FAILED {
        bail!(
            "mmap for aligned cage memory failed: {}",
            std::io::Error::last_os_error()
        );
    }

    let mapping_addr = mapping as usize;
    let Some(aligned_addr) = mapping_addr
        .checked_add(MPK_MEMORY_ALIGNMENT - 1)
        .map(|addr| addr & !(MPK_MEMORY_ALIGNMENT - 1))
    else {
        let error = std::io::Error::other("cage memory address alignment overflow");
        if unsafe { libc::munmap(mapping, mapping_size) } != 0 {
            bail!(
                "{error}; also failed to release temporary mapping: {}",
                std::io::Error::last_os_error()
            );
        }
        bail!("{error}");
    };

    let prefix_size = aligned_addr - mapping_addr;
    let suffix_addr = aligned_addr + CAGE_RESERVATION_SIZE;
    let mapping_end = mapping_addr + mapping_size;
    let suffix_size = mapping_end - suffix_addr;

    if prefix_size > 0 && unsafe { libc::munmap(mapping, prefix_size) } != 0 {
        let error = std::io::Error::last_os_error();
        if unsafe { libc::munmap(mapping, mapping_size) } != 0 {
            bail!(
                "failed to trim prefix from aligned cage memory mapping: {error}; also failed to release temporary mapping: {}",
                std::io::Error::last_os_error()
            );
        }
        bail!("failed to trim prefix from aligned cage memory mapping: {error}");
    }

    if suffix_size > 0 && unsafe { libc::munmap(suffix_addr as *mut c_void, suffix_size) } != 0 {
        let error = std::io::Error::last_os_error();
        if unsafe {
            libc::munmap(
                aligned_addr as *mut c_void,
                CAGE_RESERVATION_SIZE + suffix_size,
            )
        } != 0
        {
            bail!(
                "failed to trim suffix from aligned cage memory mapping: {error}; also failed to release remaining mapping: {}",
                std::io::Error::last_os_error()
            );
        }
        bail!("failed to trim suffix from aligned cage memory mapping: {error}");
    } //0x7ffdff5a9020

    let arena = (aligned_addr + MPK_MEMORY_SIZE) as *mut c_void;
    if unsafe { libc::mprotect(arena, GS_FORK_ARENA_SIZE, libc::PROT_NONE) } != 0 {
        let error = std::io::Error::last_os_error();
        unsafe { libc::munmap(aligned_addr as *mut c_void, CAGE_RESERVATION_SIZE) };
        bail!("failed to reserve the fork stack arena: {error}");
    }

    if let Err(error) = crate::lind_mpk::pkeys::assign_reservation(aligned_addr) {
        unsafe { libc::munmap(aligned_addr as *mut c_void, CAGE_RESERVATION_SIZE) };
        bail!("failed to assign a protection key to cage memory: {error}");
    }

    Ok(aligned_addr as *mut c_void)
}

// Stack used to call the cage's own `main`, allocated out of the cage's
// own vmmap so it is backed by memory the guest owns.
pub(super) const CAGE_STACK_SIZE: usize = 8 * 1024 * 1024;
pub const CAGE_STACK_GUARD: usize = 4096;

const DEFAULT_LDSO_PATH: &str = "/lib/ld-linux-x86-64.so.2";

/// C main entrypoint signature.
type MainFn = unsafe extern "C" fn(c_int, *const *const c_char, *const *const c_char) -> c_int;
type ExitFn = unsafe extern "C" fn(c_int) -> !;

// Size of the supervisor stack for each thread's syscall interposition.
// The first page is PROT_NONE as a guard against supervisor stack overflow.
const SUPERVISOR_STACK_SIZE: usize = 2 * 1024 * 1024; // 2 MiB usable
const SUPERVISOR_STACK_GUARD: usize = 4096; // one guard page

// arch_prctl code for setting the GS base register.
// Not always exported by the libc crate, so defined explicitly.
const ARCH_SET_GS: c_int = 0x1001;
const ARCH_GET_FS: c_int = 0x1003;

/// Allocates and initializes the per-thread context stack (see
/// `allocate_context_pages`), then installs the GS base for the calling thread.
pub(super) fn setup_gs_context(
    cageid: u64,
    os_tid: libc::pid_t,
) -> anyhow::Result<(*mut MPKSupervisorCtxStack, usize, usize)> {
    let mut fs_base = 0usize;
    let ret = unsafe {
        libc::syscall(
            libc::SYS_arch_prctl,
            ARCH_GET_FS as libc::c_long,
            &mut fs_base as *mut usize,
        )
    };
    if ret != 0 {
        bail!(
            "arch_prctl(ARCH_GET_FS) failed: {}",
            std::io::Error::last_os_error()
        );
    }

    let (context_pages, context_pages_size, gs_ptr) = allocate_context_pages()?;
    unsafe {
        std::ptr::write(
            gs_ptr,
            MPKSupervisorCtxStack::new(os_tid as u64, interpose_handlers()),
        );
        (*gs_ptr).contexts[0].cage_id = cageid;
        (*gs_ptr).contexts[1].fs_base = fs_base;
    }

    current_ctx_stack.set(gs_ptr);
    Ok((gs_ptr, context_pages, context_pages_size))
}

/// Allocates a supervisor stack and returns a `MpkThreadInfo` to be registered
/// in `the MPK cage thread map`. GS context setup is performed separately by
/// `setup_gs_context` and can also be called independently.
///
/// The context stack is created with the process-wide interposition handlers
/// (`interpose_handlers()`), so the GS context and supervisor stack must be
/// ready before the thread issues its first guest syscall.
///
/// Steps:
/// 1. `mmap` a region with a `PROT_NONE` guard page at the bottom.
/// 2. `arch_prctl(ARCH_SET_GS, gs_ptr)` — installs GS for the calling thread only.
/// 3. Return `MpkThreadInfo`; the caller inserts it into `the MPK cage thread map` keyed
///    by the current OS thread ID so it is freed when the cage or thread exits.
///
/// For fork-based cage isolation, child processes inherit the parent thread's GS value
/// and a copy of the mapped regions via fork's address-space duplication, so no
/// additional call is needed in the forked child.  For CLONE_VM in-process threads,
/// each new thread must call this function before its first intercepted syscall.
pub(super) fn setup_supervisor_stack(
    cageid: u64,
    os_tid: libc::pid_t,
) -> anyhow::Result<MpkThreadInfo> {
    crate::lind_mpk::host_rseq::disable_for_current_thread()
        .context("failed to unregister host rseq before entering an MPK cage")?;
    let (gs_ptr, context_pages, context_pages_size) = setup_gs_context(cageid, os_tid)?;

    let total_size = SUPERVISOR_STACK_GUARD + SUPERVISOR_STACK_SIZE;

    let stack_base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            total_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if stack_base == libc::MAP_FAILED {
        current_ctx_stack.set(std::ptr::null_mut());
        unsafe { libc::munmap(context_pages as *mut c_void, context_pages_size) };
        bail!(
            "mmap for supervisor stack failed: {}",
            std::io::Error::last_os_error()
        );
    }

    // Guard page: lowest page is PROT_NONE to catch supervisor stack overflow.
    let ret = unsafe { libc::mprotect(stack_base, SUPERVISOR_STACK_GUARD, libc::PROT_NONE) };
    if ret != 0 {
        current_ctx_stack.set(std::ptr::null_mut());
        unsafe { libc::munmap(stack_base, total_size) };
        unsafe { libc::munmap(context_pages as *mut c_void, context_pages_size) };
        bail!(
            "mprotect for supervisor stack guard failed: {}",
            std::io::Error::last_os_error()
        );
    }

    // Stack top is at the high end of the allocation (x86-64 stack grows down).
    let stack_top = (stack_base as usize + total_size) as u64;

    mpk_debug(format!(
        "supervisor stack (tid {}): guard=[{:p}..{:#x}], usable=[{:#x}..{:#x}], gs_data={:#x}",
        current_tid(),
        stack_base,
        stack_base as usize + SUPERVISOR_STACK_GUARD,
        stack_base as usize + SUPERVISOR_STACK_GUARD,
        stack_top,
        gs_ptr as usize,
    ));

    // Write the supervisor stack to the context stack.
    unsafe {
        (*gs_ptr).contexts[1].rsp = stack_top;
    }

    Ok(MpkThreadInfo {
        gs_data: gs_ptr,
        context_pages,
        context_pages_size,
        supervisor_stack_base: stack_base as usize,
        supervisor_stack_size: total_size,
        cage_ids: std::sync::Mutex::new(std::collections::HashSet::new()),
        exit_stack: std::sync::atomic::AtomicUsize::new(current_host_rsp()),
        child_tid: std::sync::atomic::AtomicU64::new(0),
    })
}

/// Returns the OS-level thread ID of the calling thread (Linux `gettid`).
pub(super) fn current_tid() -> libc::pid_t {
    unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t }
}

fn current_context_os_tid() -> libc::pid_t {
    unsafe { (*current_context_stack()).os_tid as libc::pid_t }
}

fn mpk_debug_enabled() -> bool {
    env::var_os("LIND_MPK_DEBUG").is_some()
}

fn mpk_debug(message: impl AsRef<str>) {
    if mpk_debug_enabled() {
        eprintln!("[lind-mpk] {}", message.as_ref());
    }
}

fn write_initial_stack_to_context_stack(
    gs_data: *mut MPKSupervisorCtxStack,
    cage_id: u64,
    entry_rsp: u64,
    pkru: u32,
) -> anyhow::Result<()> {
    if gs_data.is_null() {
        bail!("MPK GS context is null while preparing initial stack");
    }
    if LIND_MPK_MAX_CONTEXTS < 2 {
        bail!("MPK context stack capacity too small for initial setup");
    }

    unsafe {
        // Initial cage entry runs on the stack prepared by write_process_entry_stack.
        (*gs_data).contexts[0].rsp = entry_rsp;
        (*gs_data).contexts[0].cage_id = cage_id;
        // PKRU the cage is entered with (see `jmp_into_cage_asm`).
        (*gs_data).contexts[0].pkru_guest_fs_slot.pkru = pkru as u64;
        (*gs_data).current_context = 0;
    }

    Ok(())
}

/// Points the guest FS at a bootstrap TCB that ends right before this
/// thread's context-stack page, so guest code can reach the context stack
/// before glibc installs its own TLS via arch_prctl(ARCH_SET_FS). The dummy
/// TCB is writable and zeroed, and tagged with the cage's key `pkey`.
fn initialize_bootstrap_tls(
    gs_data: *mut MPKSupervisorCtxStack,
    pkey: Option<u32>,
) -> anyhow::Result<()> {
    let fs_base = prepare_bootstrap_tcb(gs_data, pkey)?;
    unsafe {
        (*gs_data).contexts[0].fs_base = fs_base;
    }
    Ok(())
}

/// Key of the cage memory at `memory_base` and the PKRU the cage runs with,
/// which only allows that key. `mmap_aligned_cage_memory` assigned the key.
fn cage_pkru(memory_base: *mut c_void) -> (u32, u32) {
    let key = crate::lind_mpk::pkeys::reservation_key(memory_base as usize)
        .expect("cage memory has no protection key");
    (key, crate::lind_mpk::pkeys::pkru_for_keys(&[key]))
}

fn merge_host_ld_env_vars(vars: &mut Vec<(String, Option<String>)>) {
    let existing: std::collections::HashSet<String> = vars.iter().map(|(k, _)| k.clone()).collect();

    for (key, value) in std::env::vars() {
        if key.starts_with("LD_") && !existing.contains(&key) {
            vars.push((key, Some(value)));
        }
    }
}

fn ensure_ld_library_path_contains_lib_elf(vars: &mut Vec<(String, Option<String>)>) {
    const ELF_LIB_DIR: &str = "/lib/elf";

    if let Some((_, value)) = vars.iter_mut().find(|(key, _)| key == "LD_LIBRARY_PATH") {
        let mut current = value.clone().unwrap_or_default();
        let has_elf_lib_dir = current.split(':').any(|segment| segment == ELF_LIB_DIR);
        if !has_elf_lib_dir {
            if current.is_empty() {
                current.push_str(ELF_LIB_DIR);
            } else {
                current.push(':');
                current.push_str(ELF_LIB_DIR);
            }
            *value = Some(current);
        }
    } else {
        vars.push(("LD_LIBRARY_PATH".to_string(), Some(ELF_LIB_DIR.to_string())));
    }
}

#[cfg(target_arch = "x86_64")]
fn current_host_rsp() -> usize {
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
fn current_host_rsp() -> usize {
    0
}

/// Writes `args` and `envs` onto the cage's own stack (`stack_top`, growing
/// down), building the argv/envp pointer arrays and their backing strings
/// entirely within memory the cage owns. Returns `(argc, argv, envp, new_rsp)`
/// where `new_rsp` is the 16-byte aligned stack pointer to call `main` with.
unsafe fn write_args_envs_to_cage_stack(
    stack_top: usize,
    args: &[String],
    envs: &[(String, Option<String>)],
) -> (c_int, *const *const c_char, *const *const c_char, usize) {
    let mut cursor = stack_top;

    let mut write_str = |s: &str| -> *const c_char {
        let bytes = s.as_bytes();
        cursor -= bytes.len() + 1; // +1 for NUL terminator
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), cursor as *mut u8, bytes.len());
            *((cursor + bytes.len()) as *mut u8) = 0;
        }
        cursor as *const c_char
    };

    let arg_ptrs: Vec<*const c_char> = args.iter().map(|s| write_str(s)).collect();
    let env_strings: Vec<String> = envs
        .iter()
        .map(|(k, v)| format!("{}={}", k, v.as_deref().unwrap_or("")))
        .collect();
    let env_ptrs: Vec<*const c_char> = env_strings.iter().map(|s| write_str(s)).collect();

    // Align down to pointer size before placing the argv/envp arrays.
    cursor &= !(std::mem::align_of::<*const c_char>() - 1);

    cursor -= (env_ptrs.len() + 1) * std::mem::size_of::<*const c_char>();
    let envp = cursor as *mut *const c_char;
    for (i, ptr) in env_ptrs.iter().enumerate() {
        unsafe { std::ptr::write(envp.add(i), *ptr) };
    }
    unsafe { std::ptr::write(envp.add(env_ptrs.len()), std::ptr::null()) };

    cursor -= (arg_ptrs.len() + 1) * std::mem::size_of::<*const c_char>();
    let argv = cursor as *mut *const c_char;
    for (i, ptr) in arg_ptrs.iter().enumerate() {
        unsafe { std::ptr::write(argv.add(i), *ptr) };
    }
    unsafe { std::ptr::write(argv.add(arg_ptrs.len()), std::ptr::null()) };

    // The SysV x86-64 ABI requires rsp to be 16-byte aligned at the `call` instruction.
    cursor &= !0xf;

    (
        args.len() as c_int,
        argv as *const *const c_char,
        envp as *const *const c_char,
        cursor,
    )
}

/// Switches to `new_rsp`, calls `main_fn`, then calls the isolated libc exit
/// function on that same stack. `new_rsp` must already be 16-byte aligned.
unsafe fn call_main_on_stack(
    new_rsp: usize,
    main_fn: MainFn,
    exit_fn: ExitFn,
    argc: c_int,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> ! {
    unsafe {
        asm!(
            "mov {new_rsp}, %rsp",
            "call *{func}",
            "mov %eax, %edi",
            "call *%r12",
            new_rsp = in(reg) new_rsp,
            func = in(reg) main_fn,
            in("r12") exit_fn, //callee saved!
            in("rdi") argc,
            in("rsi") argv,
            in("rdx") envp,
            clobber_abi("C"),
            options(att_syntax),
        );
    }
    std::hint::unreachable_unchecked()
}

unsafe fn write_process_entry_stack(
    stack_top: usize,
    args: &[String],
    envs: &[(String, Option<String>)],
    execfn: &str,
    auxv: &ProcessAuxv,
) -> usize {
    let mut cursor = stack_top;

    let mut write_str = |s: &str| -> *const c_char {
        let bytes = s.as_bytes();
        cursor -= bytes.len() + 1;
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), cursor as *mut u8, bytes.len());
            *((cursor + bytes.len()) as *mut u8) = 0;
        }
        cursor as *const c_char
    };

    let arg_ptrs: Vec<*const c_char> = args.iter().map(|s| write_str(s)).collect();
    let env_strings: Vec<String> = envs
        .iter()
        .map(|(k, v)| format!("{}={}", k, v.as_deref().unwrap_or("")))
        .collect();
    let env_ptrs: Vec<*const c_char> = env_strings.iter().map(|s| write_str(s)).collect();
    let execfn_ptr = write_str(execfn);
    let platform_ptr = write_str("x86_64");

    let mut random_bytes = [0u8; 16];
    let got = unsafe {
        libc::syscall(
            libc::SYS_getrandom,
            random_bytes.as_mut_ptr(),
            random_bytes.len(),
            0,
        )
    };
    if got != random_bytes.len() as libc::c_long {
        let seed = (current_tid() as u64) ^ (stack_top as u64) ^ (auxv.entry as u64);
        for (idx, byte) in random_bytes.iter_mut().enumerate() {
            let rotated = seed.rotate_left((idx as u32) * 5);
            *byte = (rotated as u8) ^ ((idx as u8).wrapping_mul(31));
        }
    }

    cursor -= random_bytes.len();
    unsafe {
        std::ptr::copy_nonoverlapping(random_bytes.as_ptr(), cursor as *mut u8, random_bytes.len());
    }
    let random_ptr = cursor as usize;

    cursor &= !(std::mem::align_of::<usize>() - 1);

    // No AT_SYSINFO_EHDR: the vDSO cannot be used by cages. Its data pages
    // ([vvar]) have the supervisor key and cannot be duplicated into a cage
    // (the kernel rejects mremap/ARCH_MAP_VDSO_64 for them), and its code is
    // not GS-rewritten, so in a GS-forked child it would write results to the
    // root's memory. Without it, glibc makes real syscalls through the
    // trampolines.
    let aux_entries = [
        (auxv::AT_MINSIGSTKSZ, auxv.minsigstksz),
        (auxv::AT_HWCAP, auxv.hwcap),
        (auxv::AT_PAGESZ, auxv.pagesz),
        (auxv::AT_CLKTCK, auxv.clktck),
        (auxv::AT_PHDR, auxv.phdr),
        (auxv::AT_PHENT, auxv.phent),
        (auxv::AT_PHNUM, auxv.phnum),
        (auxv::AT_BASE, auxv.base),
        (auxv::AT_FLAGS, auxv.flags),
        (auxv::AT_ENTRY, auxv.entry),
        (auxv::AT_UID, auxv.uid),
        (auxv::AT_EUID, auxv.euid),
        (auxv::AT_GID, auxv.gid),
        (auxv::AT_EGID, auxv.egid),
        (auxv::AT_SECURE, auxv.secure),
        (auxv::AT_RANDOM, random_ptr),
        (auxv::AT_HWCAP2, auxv.hwcap2),
        (auxv::AT_EXECFN, execfn_ptr as usize),
        (auxv::AT_PLATFORM, platform_ptr as usize),
    ];

    // Keep the final entry RSP 16-byte aligned while preserving strict
    // argc/argv/envp/auxv adjacency expected by ELF process startup.
    let entry_region_words =
        1 + (arg_ptrs.len() + 1) + (env_ptrs.len() + 1) + (aux_entries.len() + 1) * 2;

    let entry_region_bytes = entry_region_words * std::mem::size_of::<usize>();
    let tentative_entry_rsp = cursor
        .checked_sub(entry_region_bytes)
        .expect("entry region underflow while building process stack");
    let align_fix = tentative_entry_rsp & 0xf;
    if align_fix != 0 {
        debug_assert_eq!(align_fix, std::mem::size_of::<usize>());
        cursor -= align_fix;
    }

    cursor -= (aux_entries.len() + 1) * 2 * std::mem::size_of::<usize>();
    let auxp = cursor as *mut usize;
    for (i, (kind, value)) in aux_entries.iter().enumerate() {
        unsafe {
            std::ptr::write(auxp.add(2 * i), *kind);
            std::ptr::write(auxp.add(2 * i + 1), *value);
        }
    }
    unsafe {
        std::ptr::write(auxp.add(2 * aux_entries.len()), auxv::AT_NULL);
        std::ptr::write(auxp.add(2 * aux_entries.len() + 1), 0);
    }

    cursor -= (env_ptrs.len() + 1) * std::mem::size_of::<usize>();
    let envp = cursor as *mut usize;
    for (i, ptr) in env_ptrs.iter().enumerate() {
        unsafe { std::ptr::write(envp.add(i), *ptr as usize) };
    }
    unsafe { std::ptr::write(envp.add(env_ptrs.len()), 0) };

    cursor -= (arg_ptrs.len() + 1) * std::mem::size_of::<usize>();
    let argv = cursor as *mut usize;
    for (i, ptr) in arg_ptrs.iter().enumerate() {
        unsafe { std::ptr::write(argv.add(i), *ptr as usize) };
    }
    unsafe { std::ptr::write(argv.add(arg_ptrs.len()), 0) };

    cursor -= std::mem::size_of::<usize>();
    unsafe { std::ptr::write(cursor as *mut usize, args.len()) };

    mpk_debug(format!(
        "entry stack layout: argc@{:#x} argv@{:#x} envp@{:#x} auxv@{:#x} rsp={:#x}",
        cursor, argv as usize, envp as usize, auxp as usize, cursor,
    ));
    debug_assert_eq!(
        cursor & 0xf,
        0,
        "entry stack pointer must be 16-byte aligned"
    );

    cursor
}

unsafe fn jump_to_entrypoint(new_rsp: usize, entrypoint: usize) -> ! {
    unsafe {
        asm!(
            "mov {new_rsp}, %rsp",
            "jmp *{entry}",
            new_rsp = in(reg) new_rsp,
            entry = in(reg) entrypoint,
            options(noreturn, att_syntax),
        );
    }
}

// ── MPK syscall interposition and execution ──────────────────────────────────

/// Syscall interposition handler: forwards every native syscall issued inside
/// the isolated dlmopen namespace through 3i's dispatch table so it reaches
/// RawPOSIX for sandboxed handling, exactly like a Wasm cage.
///
/// `init_mpk` installs it as the process-wide handler, which is copied into
/// the header of every context stack (`MPKSupervisorCtxStack::handler`). The
/// glibc trampolines call it instead of entering the kernel directly.
extern "C" fn lind_syscall_handler(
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
    let nargs = _nargs.clamp(0, 6) as usize;

    let arg1 = if nargs >= 1 { a1 as u64 } else { UNUSED_ARG };
    let arg2 = if nargs >= 2 { a2 as u64 } else { UNUSED_ARG };
    let arg3 = if nargs >= 3 { a3 as u64 } else { UNUSED_ARG };
    let arg4 = if nargs >= 4 { a4 as u64 } else { UNUSED_ARG };
    let arg5 = if nargs >= 5 { a5 as u64 } else { UNUSED_ARG };
    let arg6 = if nargs >= 6 { a6 as u64 } else { UNUSED_ARG };

    let a1_cid = cage_id;
    let a2_cid = cage_id;
    let retval = crate::lind_mpk::syscalls::with_guest_fork_return(|| {
        let retval = threei::make_syscall(
            cage_id as u64, // self_cageid
            number as u64,
            0,              // _syscall_name: unused for native
            cage_id as u64, // target_cageid
            arg1,
            a1_cid,
            arg2,
            a2_cid,
            arg3,
            cage_id as u64,
            arg4,
            cage_id as u64,
            arg5,
            cage_id as u64,
            arg6,
            cage_id as u64,
        );

        // A thread committed to exit receives no further signals.
        if !crate::lind_mpk::syscalls::exit_pending(cage_id) {
            crate::lind_mpk::signals::handle_signal(cage_id, None);
        }
        retval
    });
    // Scheduling point: the syscall returned through 3i to this cage.
    crate::lind_mpk::syscalls::retire_pending_exit(Some(cage_id));
    retval
}

pub fn init_mpk(lind_manager: Arc<LindCageManager>) -> lind_if::LindResult<()> {
    LIND_MANAGER.set(lind_manager)
        .map_err(|_| lind_if::LindError::Other(lind_if::Errno::EBUSY))?;
    cage::memory::vmmap::set_debug_context_provider(
        crate::lind_mpk::RuntimeInfo::current_vmmap_debug_context,
    );
    mpk_debug("initializing lind-mpk");
    // Claim keys before cages exist and install the cage-mapping hooks.
    // Without PKU only Wasm cages can run; creating an MPK cage then fails.
    let mpk_available = match crate::lind_mpk::pkeys::init() {
        Ok(()) => true,
        Err(error) => {
            mpk_debug(format!("{error}"));
            false
        }
    };
    cage::memory::set_cage_map_hook(crate::lind_mpk::pkeys::cage_map_hook);
    cage::memory::set_cage_mmap_hook(crate::lind_mpk::pkeys::cage_mmap_hook);
    set_interpose_handlers(InterposeHandlers {
        handler: Some(lind_syscall_handler),
        make_threei_call: Some(mpk_make_threei_call_wrapper),
    });

    crate::lind_mpk::signals::register_kill_syscall_handler()
        .expect("failed to register MPK kill syscall handler");
    register_arch_prctl_syscall_handler()
        .expect("failed to register MPK arch_prctl syscall handler");
    register_set_tid_address_syscall_handler()
        .expect("failed to register MPK set_tid_address syscall handler");
    register_mmap_syscall_handler().expect("failed to register MPK mmap syscall handler");
    crate::lind_mpk::signals::register_os_signal_handlers(mpk_available)
        .expect("failed to register MPK process signal handlers");

    threei::register_trampoline(threei_const::RUNTIME_TYPE_MPK, grate_callback_trampoline, 0);

    // Frees MpkThreadInfos queued by mpk_exit_syscall_entry_inner once their OS
    // thread has actually exited (see RuntimeInfo::queue_thread_info_for_reap).
    std::thread::Builder::new()
        .name("mpk-thread-reaper".to_string())
        .spawn(crate::lind_mpk::RuntimeInfo::run_thread_info_reaper)
        .expect("failed to spawn mpk-thread-reaper thread");

    mpk_debug("lind-mpk initialized successfully");
    Ok(())
}

/// A NULL-terminated array of guest string pointers (argv/envp). `ptr` is
/// already converted to a host address; its entries are guest addresses of
/// cage `cageid`.
pub(crate) struct GuestPtrArray {
    pub(crate) ptr: *const u64,
    pub(crate) cageid: u64,
}

impl GuestPtrArray {
    /// Host address of the string at `index`, or NULL at the end of the array.
    unsafe fn get(&self, index: usize) -> *const c_char {
        sc_convert_ptr_to_host(*self.ptr.add(index), self.cageid) as *const c_char
    }
}

/// An exec image staged by [`prepare_mpk_exec`].
pub(crate) struct PreparedMpkExec {
    so_path: String,
    args: Vec<String>,
    vars: Vec<(String, Option<String>)>,
}

/// Fallible first half of MPK exec, which leaves the calling image untouched:
/// resolves the program and copies argv and envp out of the old image.
pub(crate) fn prepare_mpk_exec(
    path: &str,
    argv: GuestPtrArray,
    envp: GuestPtrArray,
) -> anyhow::Result<PreparedMpkExec> {
    // locate the .so file and canonicalize it.
    let canonical_so_path = std::fs::canonicalize(path)
        .with_context(|| format!("failed to canonicalize .so path {path:?}"))?;
    super::loader::validate_exec_image(&canonical_so_path)?;
    let so_path = canonical_so_path
        .to_str()
        .context("invalid UTF-8 in .so path")?
        .to_owned();

    mpk_debug(format!("executing new program: {}", so_path));

    let mut args = Vec::new();
    if !argv.ptr.is_null() {
        let mut i = 0;
        loop {
            let arg_ptr = unsafe { argv.get(i) };
            if arg_ptr.is_null() {
                break;
            }
            let arg_str = unsafe { CStr::from_ptr(arg_ptr) }
                .to_str()
                .context("invalid UTF-8 in argv")?
                .to_string();
            args.push(arg_str);
            i += 1;
        }
    }

    let mut vars = Vec::new();
    if !envp.ptr.is_null() {
        let mut i = 0;
        loop {
            let env_ptr = unsafe { envp.get(i) };
            if env_ptr.is_null() {
                break;
            }
            let env_str = unsafe { CStr::from_ptr(env_ptr) }
                .to_str()
                .context("invalid UTF-8 in envp")?;

            // Split "KEY=VALUE" into (KEY, Some(VALUE))
            if let Some((key, val)) = env_str.split_once('=') {
                vars.push((key.to_string(), Some(val.to_string())));
            }
            i += 1;
        }
    }
    merge_host_ld_env_vars(&mut vars);
    ensure_ld_library_path_contains_lib_elf(&mut vars);

    mpk_debug(format!(
        "parsed {} args, {} env vars",
        args.len(),
        vars.len()
    ));

    Ok(PreparedMpkExec {
        so_path,
        args,
        vars,
    })
}

/// Second half of MPK exec: tears down the cage's old namespace and memory
/// and jumps into the prepared program. Does not return on success.
pub(crate) fn exec_mpk_internal(
    cage_id: u64,
    prepared: PreparedMpkExec,
    commit: lind_if::ExecCommit,
) -> anyhow::Result<i32> {
    mpk_debug(format!("exec_mpk_internal for cage {}", cage_id));
    let PreparedMpkExec {
        so_path,
        args,
        vars,
    } = prepared;

    // Step 2: Tear down the existing namespace context now that arguments are safely copied.
    let cage = get_cage(cage_id).ok_or_else(|| anyhow::anyhow!("cage {} not found", cage_id))?;
    let current_os_tid = current_context_os_tid(); //the os tid of the forked off child
    let new_os_tid = current_tid();
    // Exec runs on this thread's supervisor stack, so the thread's
    // MpkThreadInfo must survive replacing the cage's runtime info below.
    let old_thread_info: Option<Arc<MpkThreadInfo>> = {
        let mpk_info = mpk_running_cage(cage_id).ok_or_else(|| {
            anyhow::anyhow!("cage {} does not have MPK cage state; cannot exec", cage_id)
        })?;
        mpk_info
            .running()
            .ok_or_else(|| anyhow::anyhow!("cage {cage_id} is not running"))?
            .1
            .read()
            .get(&current_os_tid)
            .map(|thread| Arc::clone(&thread.thread_info))
    };
    let old_grate_cage_ids: std::collections::HashSet<u64> = old_thread_info
        .as_ref()
        .map(|thread_info| thread_info.cage_ids.lock().unwrap().clone())
        .unwrap_or_default();
    mpk_debug(format!(
        "exec: preserving registered grate cages for tid {}: {:?}, rerigistering for new tid {}",
        current_os_tid, old_grate_cage_ids, new_os_tid
    ));
    {
        if let Some(mpk_info) = mpk_running_cage(cage_id) {
            let (image, threads) = mpk_info.running()
                .ok_or_else(|| anyhow::anyhow!("cage {cage_id} is not running"))?;
            // Release old guest stack/TLS bookkeeping while its memory is
            // still mapped; `old_thread_info` retains the supervisor stack.
            threads.write().clear();
            if image.pid == 0 {
                mpk_debug("tearing down old namespace context");
                unsafe {
                    if !image.loader_libc_handle.is_null() {
                        libc::dlclose(image.loader_libc_handle);
                    }
                    if !image.loader_cage_handle.is_null() {
                        libc::dlclose(image.loader_cage_handle);
                    }
                }
                // Unmap the old cage memory only when running in the same process
                // (cage_pid == 0).  For forked children (cage_pid != 0) the memory
                // lives in the child's address space and is reclaimed when we kill it.
                if !image.memory_base.is_null() && image.memory_size > 0 {
                    mpk_debug("unmapping old cage memory region");
                    release_cage_memory(cage_id, image.memory_base as usize);
                }
                mpk_debug("old namespace context torn down");
            } else {
                mpk_debug("old namespace context belongs to a forked child; not tearing down");
            }

            let my_pid = unsafe { libc::getpid() };
            let cage_pid = image.pid;
            // If the cage has a non-zero PID and it's different from our own,
            // kill that process (it's a forked child)
            if cage_pid != 0 {
                assert!(
                    cage_pid != my_pid,
                    "mpk_exec_internal: Cannot kill self (cage_pid={}, my_pid={})",
                    cage_pid,
                    my_pid
                );

                mpk_debug(format!(
                    "mpk_exec_internal: killing child process {}",
                    cage_pid
                ));
                unsafe {
                    libc::kill(cage_pid, libc::SIGKILL);
                }
            }
        } else {
            bail!("cage {} does not have MPK cage state; cannot exec", cage_id);
        }
    }

    commit();

    // Step 5: Reuse this thread's supervisor stack and context stack, or set
    // them up if the thread has none yet. The MpkThreadInfo is registered in
    // the MPK cage thread map below.
    let thread_info = match old_thread_info {
        Some(thread_info) => {
            thread_info.reset_for_exec(cage_id, new_os_tid);
            current_ctx_stack.set(thread_info.gs_data);
            thread_info
        }
        None => Arc::new(setup_supervisor_stack(cage_id, new_os_tid)?),
    };

    // Keep the new cage and all restored grates attached to the same
    // supervisor state for this OS thread.
    thread_info.register_cage(cage_id);
    for grate_cage_id in &old_grate_cage_ids {
        if *grate_cage_id != cage_id {
            thread_info.register_cage(*grate_cage_id);
        }
    }

    // Recreate this thread's grate stack in every cage that was registered
    // before exec replaced the current cage's MPK runtime.
    for grate_cage_id in &old_grate_cage_ids {
        if *grate_cage_id == cage_id {
            continue;
        }
        let grate_mpk_info = mpk_running_cage(*grate_cage_id).ok_or_else(|| {
            anyhow::anyhow!(
                "grate cage {} not found or not using MPK during exec",
                grate_cage_id
            )
        })?;
        let (grate_image, grate_thread_map) = grate_mpk_info.running()
            .ok_or_else(|| anyhow::anyhow!("grate cage {grate_cage_id} is not running"))?;
        let mut grate_threads = grate_thread_map.write();
        let mut grate_thread: MpkCageThreadInfo = MpkCageThreadInfo {
            thread_info: Arc::clone(&thread_info),
            grate_cage_id: *grate_cage_id,
            stack_addr: std::sync::atomic::AtomicUsize::new(0),
            stack_base: 0,
            stack_size: 0,
            fs_base: 0,
            dtv: std::ptr::null_mut(),
            dtv_size: 0,
        };
        grate_thread.allocate_grate_stack()?;
        grate_thread.initialize_grate_tls(&grate_image)?;
        grate_threads.insert(new_os_tid, grate_thread);
        mpk_debug(format!(
            "exec: restored grate stack for cage {} and tid {}",
            grate_cage_id, new_os_tid
        ));
    }

    // Step 6: Reserve the guest address space and stack arena.
    mpk_debug("reserving MPK cage memory and stack arena");
    let memory_base = mmap_aligned_cage_memory()?;
    mpk_debug(format!("new cage memory mapped at {memory_base:p}"));
    let heap_start_page = MPK_HEAP_START_OFFSET >> PAGESHIFT;
    cage::init_vmmap(
        cage_id,
        memory_base as usize,
        memory_base as usize,
        Some(heap_start_page),
        VmmapBitWidth::Vmmap64Bit,
    );
    if let Err(error) = register_stack_arena(cage_id, memory_base as usize) {
        crate::lind_mpk::pkeys::release_reservation(memory_base as usize);
        unsafe { libc::munmap(memory_base, CAGE_RESERVATION_SIZE) };
        return Err(error);
    }

    // Step 7: Load custom ld.so + target binary into cage vmmap.
    let loaded = {
        let mut vmmap = cage.vmmap.write();
        match mpk_load_ldso_and_binary_with_info(DEFAULT_LDSO_PATH, &so_path, &mut vmmap) {
            Ok(v) => v,
            Err(e) => {
                crate::lind_mpk::pkeys::release_reservation(memory_base as usize);
                unsafe { libc::munmap(memory_base, CAGE_RESERVATION_SIZE) };
                return Err(e);
            }
        }
    };
    let dl_allocate_tls: DlAllocateTlsF =
        unsafe { std::mem::transmute(loaded.dl_allocate_tls_ptr as usize) };
    let process_auxv = match build_process_auxv(&so_path, &loaded) {
        Ok(v) => v,
        Err(e) => {
            crate::lind_mpk::pkeys::release_reservation(memory_base as usize);
            unsafe { libc::munmap(memory_base, CAGE_RESERVATION_SIZE) };
            return Err(e);
        }
    };

    // Step 8: Update RuntimeInfo.
    let (pkey, pkru) = cage_pkru(memory_base);
    let image = MpkImage {
        loader_cage_handle: std::ptr::null_mut(),
        loader_libc_handle: std::ptr::null_mut(),
        dl_allocate_tls,
        pid: 0,
        memory_base,
        memory_size: MPK_MEMORY_SIZE,
        pkru,
    };
    let cage_thread = MpkCageThreadInfo {
        thread_info: Arc::clone(&thread_info),
        grate_cage_id: cage_id,
        fs_base: 0,
        stack_addr: std::sync::atomic::AtomicUsize::new(0),
        stack_base: 0,
        stack_size: 0,
        dtv: std::ptr::null_mut(),
        dtv_size: 0,
    };
    if let Err(error) = replace_mpk_image(cage_id, image, (new_os_tid, cage_thread)) {
        crate::lind_mpk::pkeys::release_reservation(memory_base as usize);
        unsafe { libc::munmap(memory_base, CAGE_RESERVATION_SIZE) };
        return Err(error);
    }
    crate::lind_mpk::signals::register_mpk_memory_region(
        cage_id,
        memory_base as usize,
        MPK_MEMORY_SIZE,
    );
    cage.runtime_type
        .store(threei_const::RUNTIME_TYPE_MPK, Ordering::Release);
    mpk_debug(format!(
        "updated MPK cage state for cage {} (main tid={})",
        cage_id, new_os_tid
    ));

    lind_signal_init_native(
        cage_id,
        Arc::new(AtomicU64::new(0)),
        THREAD_START_ID, //this is the first thread of the new cage
        true,            /* this is the main thread */
        true,            /* MPK installs the host SIGUSR2 handler */
    );
    cage::signal_may_trigger(cage_id);
    mpk_debug(format!(
        "initialized lind signal handling for cage {}",
        cage_id
    ));

    // Note: register_mpk_handler_for_cage does not need to be called.

    // Step 9: Allocate a stack for the guest inside the cage's own vmmap,
    // write argc/argv/envp entry layout, then jump into ld.so.
    let (_, cage_stack_top) = allocate_stack_in_vmmap(cage_id, CAGE_STACK_GUARD, CAGE_STACK_SIZE)?;
    record_guest_stack(
        new_os_tid,
        cage_stack_top - CAGE_STACK_SIZE,
        CAGE_STACK_SIZE,
    );
    let entry_rsp =
        unsafe { write_process_entry_stack(cage_stack_top, &args, &vars, &so_path, &process_auxv) };
    // A GS-forked cage that execs runs a program of its own: no offset.
    set_gs_base(0);

    mpk_debug(format!(
        "jumping to ld.so entrypoint {:#x} on cage stack rsp={:#x} (binary_entry={:#x})",
        loaded.ldso_entrypoint, entry_rsp, loaded.binary_entrypoint,
    ));

    write_initial_stack_to_context_stack(thread_info.gs_data, cage_id, entry_rsp as u64, pkru)?;
    initialize_bootstrap_tls(thread_info.gs_data, Some(pkey))?;

    // The jump abandons any grate dispatch frames that led to this exec.
    threei::abandon_grate_dispatches();

    cage.finish_initialization();
    // Grate callbacks during exec can reuse contexts[1] for the grate. The
    // new image's first syscall must instead enter on the supervisor stack
    // with this host thread's TLS.
    let supervisor_fs: usize;
    unsafe {
        std::arch::asm!("rdfsbase {}", out(reg) supervisor_fs, options(nostack, preserves_flags));
        (*thread_info.gs_data).contexts[1] = MPKSupervisorContext {
            rsp: (thread_info.supervisor_stack_base + thread_info.supervisor_stack_size) as u64,
            fs_base: supervisor_fs,
            ..Default::default()
        };
    }
    jmp_into_cage_prepared_gs_naked(loaded.ldso_entrypoint);
    unreachable!("jmp_into_cage_prepared_gs_naked returned unexpectedly");
}

/// Launch parameters for the initial MPK cage, taken from the lind-boot
/// command line.
pub struct MpkLaunch {
    /// Program path (argv[0]) followed by its arguments.
    pub args: Vec<String>,
    /// `--env` variables; `None` inherits the host value.
    pub vars: Vec<(String, Option<String>)>,
    /// Disable syscall interposition (`--no-interpose`).
    pub no_interpose: bool,
}

pub(crate) struct PreparedMpkInitial {
    launch: MpkLaunch,
    so_path: String,
    reservation: Arc<InitialMpkReservation>,
    loaded: LoadedImagesInfo,
    process_auxv: ProcessAuxv,
}

impl PreparedMpkInitial {
    pub(crate) fn set_argv0(&mut self, value: String) {
        self.launch.args[0] = value;
    }
}

pub(crate) struct InitialMpkReservation(std::sync::atomic::AtomicUsize);

impl InitialMpkReservation {
    pub(crate) fn new() -> anyhow::Result<Self> {
        Ok(Self(std::sync::atomic::AtomicUsize::new(
            mmap_aligned_cage_memory()? as usize,
        )))
    }

    pub(crate) fn base(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn take(&self) -> usize {
        self.0.swap(0, Ordering::AcqRel)
    }
}

impl Drop for InitialMpkReservation {
    fn drop(&mut self) {
        let base = self.0.swap(0, Ordering::AcqRel);
        if base != 0 {
            if unsafe {
                libc::munmap(base as *mut c_void, CAGE_RESERVATION_SIZE)
            } != 0
            {
                eprintln!(
                    "[lind-mpk] failed to release initial cage reservation: {}",
                    std::io::Error::last_os_error()
                );
            } else {
                crate::lind_mpk::pkeys::release_reservation(base);
            }
        }
    }
}

/// Prepare the initial image without creating its guest thread.
pub(crate) fn prepare_initial_mpk(
    launch: MpkLaunch,
    cage_id: u64,
    reservation: Arc<InitialMpkReservation>,
) -> anyhow::Result<PreparedMpkInitial> {
    let so_path = launch.args.first().context("missing MPK program path")?;
    let canonical_so_path =
        std::fs::canonicalize(so_path).context("failed to canonicalize .so path")?;
    let so_path = canonical_so_path
        .to_str()
        .context("invalid UTF-8 in .so path")?
        .to_owned();

    let cage = get_cage(cage_id).ok_or_else(|| anyhow::anyhow!("cage {} not found", cage_id))?;
    register_stack_arena(cage_id, reservation.base())?;
    let loaded = mpk_load_ldso_and_binary_with_info(
        DEFAULT_LDSO_PATH,
        &so_path,
        &mut cage.vmmap.write(),
    )?;
    let process_auxv = build_process_auxv(&so_path, &loaded)?;
    Ok(PreparedMpkInitial {
        launch,
        so_path,
        reservation,
        loaded,
        process_auxv,
    })
}

pub(super) fn enter_initial_mpk(
    image: PreparedMpkInitial,
    cage_id: u64,
    entry: Arc<MpkCage>,
    ready: &std::sync::mpsc::Sender<lind_if::LindResult<()>>,
) -> anyhow::Result<i32> {
    let mut startup = InitialMpkCageCleanup {
        cage_id,
        entry,
        armed: true,
    };
    let entry = &startup.entry;
    let mut lifecycle = entry.lifecycle.write().unwrap();
    anyhow::ensure!(
        matches!(*lifecycle, InitialMpkState::Starting),
        "MPK cage {cage_id} was terminated before startup"
    );
    let thread_info = setup_supervisor_stack(cage_id, current_tid())?;
    let cage = get_cage(cage_id).ok_or_else(|| anyhow::anyhow!("cage {} not found", cage_id))?;
    let memory_base = image.reservation.base() as *mut c_void;
    let loaded = image.loaded;
    let dl_allocate_tls: DlAllocateTlsF =
        unsafe { std::mem::transmute(loaded.dl_allocate_tls_ptr as usize) };

    let tid = current_tid();
    thread_info.register_cage(cage_id);
    let gs_data = thread_info.gs_data;
    let (pkey, pkru) = cage_pkru(memory_base);
    let running_image = MpkImage {
        loader_cage_handle: std::ptr::null_mut(),
        loader_libc_handle: std::ptr::null_mut(),
        dl_allocate_tls,
        pid: 0,
        memory_base,
        memory_size: MPK_MEMORY_SIZE,
        pkru,
    };
    let mut threads = std::collections::HashMap::new();
    threads.insert(tid, MpkCageThreadInfo {
        thread_info: Arc::new(thread_info),
        grate_cage_id: cage_id,
        stack_addr: std::sync::atomic::AtomicUsize::new(0),
        stack_base: 0,
        stack_size: 0,
        fs_base: 0,
        dtv: std::ptr::null_mut(),
        dtv_size: 0,
    });
    image.reservation.0.store(0, Ordering::Release);
    let mut cleanup = InitialMpkRuntimeCleanup {
        cage_id,
        image: running_image,
        armed: true,
    };
    crate::lind_mpk::signals::register_mpk_memory_region(
        cage_id,
        memory_base as usize,
        MPK_MEMORY_SIZE,
    );
    cage.runtime_type
        .store(threei_const::RUNTIME_TYPE_MPK, Ordering::Release);
    mpk_debug(format!(
        "MPK cage state stored in cage {} (main tid={})",
        cage_id, tid
    ));

    // Step 3: Notify threei of the cage runtime type
    // (syscall handler registration is now done once at boot by shims::register_syscall_entries)
    threei::set_cage_runtime(cage_id, threei_const::RUNTIME_TYPE_MPK);
    register_mpk_handler_for_cage(cage_id)?;

    // Step 4: initialize signalling

    lind_signal_init_native(
        cage_id,
        Arc::new(AtomicU64::new(0)),
        THREAD_START_ID, //this is the first thread of the new cage
        true,            /* this is the main thread */
        true,            /* MPK installs the host SIGUSR2 handler */
    );
    cage::signal_may_trigger(cage_id);

    // Step 5: Allocate a stack for the guest inside the cage's own vmmap and
    // write argc/argv/envp entry layout.
    let (_, cage_stack_top) = allocate_stack_in_vmmap(cage_id, CAGE_STACK_GUARD, CAGE_STACK_SIZE)?;
    record_guest_stack(tid, cage_stack_top - CAGE_STACK_SIZE, CAGE_STACK_SIZE);
    let mut launch_vars = image.launch.vars.clone();
    merge_host_ld_env_vars(&mut launch_vars);
    ensure_ld_library_path_contains_lib_elf(&mut launch_vars);

    let entry_rsp = unsafe {
        write_process_entry_stack(
            cage_stack_top,
            &image.launch.args,
            &launch_vars,
            &image.so_path,
            &image.process_auxv,
        )
    };

    mpk_debug(format!(
        "jumping to ld.so entrypoint {:#x} on cage stack rsp={:#x} (binary_entry={:#x})",
        loaded.ldso_entrypoint, entry_rsp, loaded.binary_entrypoint,
    ));

    write_initial_stack_to_context_stack(gs_data, cage_id, entry_rsp as u64, pkru)?;
    initialize_bootstrap_tls(gs_data, Some(pkey))?;
    // The new thread inherits the GS base of the thread that spawned it,
    // e.g. a GS-forked cage that exec'd into another runtime and back.
    set_gs_base(0);

    // Step 6: Transfer control to the loader entrypoint; execution returns via guest exit paths.
    ready
        .send(Ok(()))
        .map_err(|error| anyhow::anyhow!("initial MPK startup receiver disappeared: {error}"))?;
    *lifecycle = InitialMpkState::Running {
        image: running_image,
        threads: Arc::new(cage::RwLock::new(threads)),
    };
    // Guest entry does not unwind this Rust frame. From here, normal cage
    // teardown owns cleanup rather than the startup-failure guard.
    cleanup.armed = false;
    drop(cleanup);
    drop(lifecycle);
    startup.armed = false;
    drop(startup);
    drop(image);
    cage.finish_initialization();
    jmp_into_cage_prepared_gs_naked(loaded.ldso_entrypoint);
    unreachable!("jmp_into_cage_prepared_gs_naked returned unexpectedly");
}

/// Removes a failed startup's entry after the lifecycle guard is released.
struct InitialMpkCageCleanup {
    cage_id: u64,
    entry: Arc<MpkCage>,
    armed: bool,
}

impl Drop for InitialMpkCageCleanup {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.entry.lifecycle.write().unwrap_or_else(|poisoned| {
                eprintln!("[lind-mpk] cage {} lifecycle lock poisoned during startup", self.cage_id);
                poisoned.into_inner()
            });
            if !matches!(*state, InitialMpkState::Terminating | InitialMpkState::Terminated { .. }) {
                state.terminate();
                if !remove_mpk_cage(self.cage_id, &self.entry) {
                    eprintln!("[lind-mpk] cage {} changed during startup cleanup", self.cage_id);
                }
            }
        }
    }
}

/// Rolls back startup after reservation ownership transfers to the runtime table.
/// An early return (including `?`) or panic unwinding drops this guard and
/// releases the partially registered runtime state. Disarmed before guest entry;
/// process exit and abort do not run Rust destructors.
struct InitialMpkRuntimeCleanup {
    cage_id: u64,
    image: MpkImage,
    armed: bool,
}

impl Drop for InitialMpkRuntimeCleanup {
    fn drop(&mut self) {
        if self.armed {
            if let Some(cage) = get_cage(self.cage_id) {
                cage.epoch_handler.remove(&THREAD_START_ID);
                cage.os_tid_map.remove(&THREAD_START_ID);
            }
            crate::lind_mpk::gs_fork::forget_guest_stack(current_tid());
            current_ctx_stack.set(std::ptr::null_mut());
            crate::lind_mpk::syscalls::release_cage_runtime(self.cage_id, Some(self.image));
            threei::remove_cage_runtime(self.cage_id);
        }
    }
}

pub fn configure_initial_mpk(no_interpose: bool) {
    NO_INTERPOSE.store(no_interpose, Ordering::Release);
    if no_interpose {
        mpk_debug("--no-interpose: syscall interposition disabled");
        set_interpose_handlers(InterposeHandlers::default());
    }
}

#[cfg(test)]
mod startup_cleanup_tests {
    use super::*;
    use crate::lind_mpk::RuntimeInfo::{insert_mpk_cage, mpk_cage};
    use sysdefs::constants::lind_platform_const::MAX_CAGEID;

    #[test]
    fn failed_startup_removes_its_entry_but_not_a_replacement() {
        let id = (MAX_CAGEID - 12) as u64;
        let entry = Arc::new(MpkCage::new(InitialMpkState::Starting));
        assert!(insert_mpk_cage(id, Arc::clone(&entry)).is_ok());
        drop(InitialMpkCageCleanup {
            cage_id: id,
            entry: Arc::clone(&entry),
            armed: true,
        });
        assert!(mpk_cage(id).is_none());
        assert!(matches!(*entry.lifecycle.read().unwrap(), InitialMpkState::Terminated { .. }));

        let replacement = Arc::new(MpkCage::new(InitialMpkState::Reserving));
        assert!(insert_mpk_cage(id, Arc::clone(&replacement)).is_ok());
        drop(InitialMpkCageCleanup {
            cage_id: id,
            entry,
            armed: true,
        });
        assert!(Arc::ptr_eq(&mpk_cage(id).unwrap(), &replacement));
        assert!(remove_mpk_cage(id, &replacement));
    }

    #[test]
    fn failed_startup_does_not_remove_a_terminating_cage() {
        let id = (MAX_CAGEID - 14) as u64;
        let entry = Arc::new(MpkCage::new(InitialMpkState::Terminating));
        assert!(insert_mpk_cage(id, Arc::clone(&entry)).is_ok());
        drop(InitialMpkCageCleanup {
            cage_id: id,
            entry: Arc::clone(&entry),
            armed: true,
        });
        assert!(Arc::ptr_eq(&mpk_cage(id).unwrap(), &entry));
        assert!(matches!(*entry.lifecycle.read().unwrap(), InitialMpkState::Terminating));
        assert!(remove_mpk_cage(id, &entry));
    }
}
