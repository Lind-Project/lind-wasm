mod cli;
mod clone;
mod exec;
mod exit;
mod lind_wasmtime;
mod shims;

use crate::{
    cli::CliOptions,
    lind_wasmtime::precompile_module,
};
use lind_if::{LindArgVec, LindImageOptions, LindInitArgs, LindInitRuntimeArgs, LindRuntime};
use lind_runtimes::lind_mpk::lind_if::MpkRuntime;
use typemap::{BinaryFileType, detect_binary_type};

use clap::Parser;
use libc;
use std::ffi::CString;
use std::path::Path;

use rawposix::init::{rawposix_shutdown, rawposix_start};
use sysdefs::constants::LINDFS_ROOT;
use wasmtime_lind_multi_process::CAGE_START_ID;
use wasmtime_lind_utils::LindCageManager;
use std::sync::Arc;
use sysdefs::logging::{config_from_env, init_lind_logger};

/// Helper function which `chroot`s to `lindfs`.
///
/// - check if LINDFS_ROOT exists
/// - chroot to LINDFS_ROOT
/// - chdir to new '/'
fn chroot_to_lindfs() {
    unsafe {
        let lindfs_path = CString::new(LINDFS_ROOT).unwrap();

        if !Path::new(LINDFS_ROOT).is_dir() {
            panic!("The configured lindfs does not exist: {}", LINDFS_ROOT);
        }

        let ret = libc::chroot(lindfs_path.as_ptr());
        if ret != 0 {
            panic!(
                "Failed to chroot to {}: {}",
                LINDFS_ROOT,
                std::io::Error::last_os_error()
            );
        }
        let root = CString::new("/").unwrap();
        let ret = libc::chdir(root.as_ptr());
        if ret != 0 {
            panic!(
                "Failed to chdir to / after chroot: {}",
                std::io::Error::last_os_error()
            )
        }
    }
}

/// Entry point of the lind-boot executable.
///
/// The expected invocation follows: the first non-flag argument specifies the
/// Wasm binary to execute and all remaining arguments are forwarded verbatim to
/// the guest program:
///
///     lind-boot [flags...] wasm_file.wasm arg1 arg2 ...
///
/// All process lifecycle management, runtime initialization, and error
/// handling semantics are delegated to `execute.rs`.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize the Lind logger from environment variables before anything else.
    // Falls back to defaults (stderr, PanicAndExit, all categories) on error.
    let _ = init_lind_logger(config_from_env().unwrap_or_default());

    let lindboot_cli = CliOptions::parse();

    // AOT-compile only — no runtime needed
    if lindboot_cli.precompile {
        precompile_module(&lindboot_cli)?;
        return Ok(());
    }

    // Fork snapshots need this descriptor after the guest filesystem chroot.
    lind_runtimes::prepare_memory_snapshot()?;

    // Not a precompile command, chroot to lindfs
    chroot_to_lindfs();

    // Initialize RawPOSIX and register RawPOSIX syscalls with 3i
    rawposix_start(0);

    // Create the shared cage lifecycle manager once, before routing to any backend.
    // Both the Wasmtime and MPK paths share the same manager so cage counts and
    // shutdown synchronisation are consistent regardless of the binary type.
    let lind_manager = Arc::new(LindCageManager::new(0));
    lind_manager.increment(); // account for the first cage about to be created

    let runtime_args = LindInitRuntimeArgs {
        cage_manager: lind_manager.clone(),
        debug: lindboot_cli.debug,
        enable_fpcast: lindboot_cli.enable_fpcast,
        wasmtime_backtrace: lindboot_cli.wasmtime_backtrace,
        no_interpose: lindboot_cli.no_interpose,
        internal_memory_reservation: lindboot_cli.lind_internal_memory_reservation,
    };
    shims::WASM_RUNTIME.init_runtime(&runtime_args)
        .map_err(|error| format!("Wasm runtime initialization failed: {error:?}"))?;
    MpkRuntime.init_runtime(&runtime_args)
        .map_err(|error| format!("MPK runtime initialization failed: {error:?}"))?;
    #[cfg(feature = "lfi")]
    shims::LFI_RUNTIME.init_runtime(&runtime_args)
        .map_err(|error| format!("LFI runtime initialization failed: {error:?}"))?;

    // Register the unified clone/exec/exit shims before creating any cage.
    shims::register_syscall_entries();
    shims::set_exec_image_options(
        lindboot_cli.preloads.clone(),
        lindboot_cli.thread_stack_size,
    );

    // Detect the binary format from the file magic and route to the
    // appropriate runtime backend:
    //   - .lfi static-PIE      → LFI execution
    //   - ELF  (.so / native)  → MPK-isolated dlmopen execution
    //   - Wasm (.wasm/.cwasm)  → Wasmtime execution
    //
    // All exit semantics are normalized to a single i32 exit code inside
    // each backend. EX_SOFTWARE (70) signals a runtime-level failure.
    let binary_path = std::path::Path::new(lindboot_cli.wasm_file());
    let file_type = detect_binary_type(binary_path);

    let runtime_type = if binary_path.extension().is_some_and(|extension| extension == "lfi") {
        #[cfg(feature = "lfi")]
        {
            threei::threei_const::RUNTIME_TYPE_LFI
        }
        #[cfg(not(feature = "lfi"))]
        {
            eprintln!("Error: LFI support is not enabled in this lind-boot build.");
            std::process::exit(sysdefs::constants::EX_SOFTWARE);
        }
    } else {
        match file_type {
            BinaryFileType::ElfSo => threei::threei_const::RUNTIME_TYPE_MPK,
            BinaryFileType::Wasm | BinaryFileType::CWasm | BinaryFileType::Unknown => {
                threei::threei_const::RUNTIME_TYPE_WASMTIME
            }
            BinaryFileType::ElfExe => {
                eprintln!("Error: Executable ELF binaries are not yet supported. Please use a shared object (.so) or Wasm binary (.wasm/.cwasm).");
                std::process::exit(sysdefs::constants::EX_SOFTWARE);
            }
        }
    };
    //FIXME: This should be cleaner, probably by using a match statement
    let is_mpk = runtime_type == threei::threei_const::RUNTIME_TYPE_MPK;
    let init_args = LindInitArgs {
        argv: LindArgVec::Host(
            lindboot_cli.args.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
        ),
        envp: LindArgVec::Host(
            lindboot_cli.vars.iter().filter_map(|(key, value)| {
                let value = match value {
                    Some(value) => value.clone(),
                    None if is_mpk => String::new(),
                    None => std::env::var(key).ok()?,
                };
                Some(format!("{key}={value}").into_bytes())
            }).collect(),
        ),
        options: Some(LindImageOptions {
            executable_bytes: lindboot_cli.wasm_bytes.clone(),
            preloads: lindboot_cli.preloads.clone(),
            thread_stack_size: lindboot_cli.thread_stack_size,
        }),
    };
    let path = lindboot_cli.wasm_file().to_owned();

    //FIXME: This configuration should be generic, not runtime specific
    let cage_id = CAGE_START_ID as u64;
    if let Err(error) = shims::start_initial_cage(cage_id, runtime_type, &path, &init_args) {
        eprintln!("{error:?}");
        std::process::exit(sysdefs::constants::EX_SOFTWARE);
    }

    // Each runtime reports cage completion after its last thread retires.
    // The initial thread has no special role in process-wide shutdown.
    let exit_code = lind_manager.wait();
    rawposix_shutdown();
    std::process::exit(exit_code);
}
