# lind-boot

lind-boot is the command-line bootstrap for Lind. It initializes RawPOSIX,
configures runtimes, registers dispatch shims, and starts the initial Wasm or
MPK cage through Lind-IF. Wasmtime execution and its host state live in
`lind-runtimes`, not in the boot CLI.

## Directory Layout

```text
src/
├── main.rs
├── cli.rs
├── clone.rs
├── exec.rs
├── exit.rs
├── shims.rs
└── lind_wasmtime/
    └── mod.rs                 # precompile wrapper
```

`shims.rs` remains the active clone, exec, and exit dispatch. Clone is the
universal handler: it classifies the clone flags (fork, pthread clone, or
unsupported) and calls `LindRuntime::duplicate_cage`/`duplicate_thread` on
the cage's runtime. Core allocates the new thread ID
(`cage::alloc_thread_id`; a forked child starts as `cage::MAIN_THREAD_ID`) and
passes both results in `LindThreadDuplicateArgs` (parent: child cage ID or new
thread ID; child: 0). Exec stages the new image with
`init_cage(staging, path, args, true)`, creates its main thread with
`create_thread`, and commits it with `apply_staging_cage`; the staging ID is a
synthetic `(1 << 32) | target` that is never in the cage table. Exit calls
`terminate_thread` with the exit status, which commits the thread to exit and returns; the runtime
retires the thread at its next scheduling point and reports it with Core's
`lind_if::LindCore::thread_exited` (registered here as `cage::CORE`), which
calls `terminate_cage` after the last thread. The MPK runtime (loader, execution,
`gs_fork`, syscalls, signals, trampolines) lives in `lind-runtimes::lind_mpk`;
`main.rs` launches ELF programs through the common `start_initial_cage` path,
which calls the MPK runtime's Lind-IF `init_cage` and `create_thread` operations.
After startup, the main host thread waits on the shared cage manager for the
last thread of the last cage, across all runtimes. It then runs RawPOSIX
shutdown and exits with the last completed cage's status; it does not wait
specifically for the initial thread or receive an initial-worker result.
The Wasm runtime is `lind_runtimes::lind_wasm::lind_if::WasmRuntime`. Its
`HostCtx`, Wasmtime execution, trampoline and per-cage initial image state live
in `lind-runtimes::lind_wasm`; they do not depend on boot's `CliOptions`.
Comments in the exec and exit handlers list the steps for the paths that are
still unsupported (cross-runtime exec, terminating another thread).
The new `clone.rs`, `exec.rs`, and `exit.rs` modules are reserved for the
eventual replacement of the shims. The draft interface lives in
the [`lind-if`](../../lind-if) crate; the Wasm and MPK
implementations are scaffolded in [`lind-runtimes`](../../lind-runtimes).
Memory operations now follow
`RawPOSIX -> 3i -> shims.rs -> LindRuntime::do_mmap/do_mprotect/do_munmap`.
RawPOSIX keeps argument validation, fd/address translation, and Vmmap updates;
the runtime receives host addresses and host fds. The internal requests use
syscall numbers 9, 10, and 11 with the affected cage in `arg1_cageid`, separate
from the guest-facing RawPOSIX handlers. Results retain full-width addresses or
negative errnos. Runtime `do_munmap` is a plain host unmap. Guest `munmap` and
`brk` shrinking keep the runtime reservation because RawPOSIX itself requests a
fixed anonymous `PROT_NONE` `do_mmap` over the released range instead of
calling `do_munmap`. MPK protection-key management (`pkeys`) lives in
`lind-runtimes::lind_mpk`; MPK `do_mmap` uses it directly so fixed mappings
inside a reservation keep the cage's key, and MPK initialization installs its
hooks into `cage` for legacy mapping paths.
Signals follow `Lind-Core -> LindRuntime::notify_signal`: `register_syscall_entries`
registers both runtimes with `cage` by runtime type (`cage::register_runtime`),
and `cage` depends only on `lind-if`, not on the implementations. Core queues
the signal and calls `lind_notify_signal` for every queued signal and again
when signals are unblocked. If Core's bookkeeping holds a deliverable signal,
the runtime marks the selected thread's epoch and interrupts it with `SIGUSR2`,
and the thread then dequeues the signal itself via `lind_get_first_signal`.
Notifications for still-blocked signals leave the thread undisturbed, so
blocking calls do not fail with `EINTR`.
Some other draft operations remain unimplemented and return `ENOSYS`.

## How To Use

```sh
# Compile
cargo build

# Run program
./target/lind-boot [flags...] wasm_file.wasm arg1 arg2 ...
```

Supported flags:

```sh
    --verbose
    --debug
    --env NAME[=VAL]
```

## Design Overview

Boot passes shared settings and the common cage manager to each runtime's
`init_runtime` using `LindInitRuntimeArgs`. It passes the selected program's
arguments, environment, executable bytes, preloads and thread stack size in
`LindInitArgs`. The Wasm runtime then prepares its own engine, memory and
`HostCtx`; `create_thread` transfers the prepared image's ownership to a host
worker. Its trampoline and VMContext pool support syscall re-entry.

