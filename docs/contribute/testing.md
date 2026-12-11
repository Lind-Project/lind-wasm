# Testing
This document is a practical guide to setting up and using the Lind testing
infrastructure. It outlines the steps needed to run the test suites, execute unit
tests and grate tests, and understand the results produced by the test suite, and how to
contribute new tests to the framework.

Since Lind is currently limited to the AMD64 architecture, Docker is used to
provide a consistent and controlled testing environment across different host
systems.
You can install [Docker from its website](https://docs.docker.com/engine/install/).

## Testing Workflow

### LFI target

LFI guests use the `x86_64_lfi-linux-musl-clang` cross-compiler and are
static-PIE files with a `.lfi` suffix. Install the LFI toolchain on `PATH`, or
set `LFI_CC` to the compiler executable. Build `lind-boot` with the `lfi`
feature and set `LFI_LIB_DIR`, `LFI_INCLUDE_DIR`, and `LFI_CORE_INCLUDE_DIR`
to the directories containing `liblfi-linux.a`, `lfi_linux.h`, and the LFI
core headers respectively. Install that binary as `build/lind-boot`.

```bash
lind-clang --target lfi tests/unit-tests/process_tests/deterministic/hello.c
lind-wasm hello.lfi
python3 scripts/test/test_runner.py --target lfi --harness wasmtestreport --category math
python3 scripts/test/test_runner.py --target lfi --harness statictestreport
python3 scripts/test/test_runner.py --target lfi --harness gratetestreport
```

The test runner uses its normal Lind filesystem and also runs native test
programs. Use an isolated filesystem/container when running the suite. LFI
currently has no fork, exec, dynamic linking, or grate invocation; the grate
harness reports those tests as unsupported. C++ smoke tests are not compiled
for LFI.

1. Clone the repo using 
```
git clone https://github.com/Lind-Project/lind-wasm.git
```
2. Change directory to repo 
```
cd lind-wasm
```
3. Build Docker Image 
```
docker build --platform=linux/amd64 -f Docker/Dockerfile.e2e -t dev --target base .
```
4. Run the image 
```bash
# Note: The `-v` option mounts your repo into the container. This means, you can
# live-edit the files in the container using your host editor. And files created
# or edited in the container, e.g. when running `make`, persist on the host.

docker run --platform=linux/amd64 -v $(PWD):/lind -w /lind -it dev /bin/bash
```
5. Build the toolchain (runtime, glibc sysroot and `lindfs`)
```
# this may take a while ...
make build
```
6. Run the test suite 
```
./scripts/test/harnesses/wasmtestreport.py
```
Run `scripts/test/harnesses/wasmtestreport.py --help` to list available usage options.

### Native MPK startup regression

The native dynamic loader calls `uname` (Linux x86-64 syscall 63) during
startup. RawPOSIX must register it even for programs that do not call it
themselves. The handler accepts an already-translated host pointer and returns
negative errno values, like the other RawPOSIX handlers.

Run the dispatch/layout/error regression and the native startup smoke test in
your development container:

```bash
cargo test --manifest-path src/rawposix/Cargo.toml \
  --features fdtables-dashmaparray --test uname
make lind-boot
lind-clang --target mpk tests/unit-tests/process_tests/deterministic/hello.c
LIND_MPK_DEBUG=1 lind-wasm hello
```

The smoke test should print `wark` and exit with status 0, without a missing
syscall-handler panic.

### Native MPK scheduling regression

Host glibc's restartable-sequence registration lives in supervisor-key TLS.
Before a host thread enters an MPK cage, Lind unregisters that thread's host
rseq area so the kernel can schedule or signal it while guest PKRU denies
access to supervisor memory. Threads used only by the supervisor retain their
normal host registration.

In the development container, run the focused Rust regressions and the
thread-and-fork scheduling and stack-reuse test:

```bash
cargo test --manifest-path src/lind-boot/Cargo.toml host_rseq
python3 scripts/test/test_runner.py --target mpk --harness wasmtestreport -- \
  --skip-libcpp --testfiles \
  tests/unit-tests/process_tests/deterministic/pkru_context_switch.c
```

The complete native suite is `python3 scripts/test/test_runner.py --target mpk`.

### Native MPK mapping and release regressions

Replacing a cage mapping with `MAP_FIXED` resets its protection key to the
supervisor key. Tagging it afterward is not sufficient: another guest thread
can access the mapping between those two operations. Lind prepares and tags a
temporary mapping, then moves it into place with `mremap`, preserving its key.
Mapping allocation also keeps the vmmap write lock through address selection,
mapping, and bookkeeping so concurrent allocators cannot reuse the same range.

Run the mapping tests and the release-build regressions inside the development
container:

```bash
make lind-boot
cargo test --manifest-path src/lind-boot/Cargo.toml lind_mpk::pkeys::
sudo -E python3 scripts/test/test_runner.py --target mpk --harness wasmtestreport -- \
  --skip-libcpp --testfiles \
  tests/unit-tests/file_tests/deterministic/clock_gettime_highlevel.c \
  tests/unit-tests/memory_tests/deterministic/fork_large_memory.c \
  tests/unit-tests/process_tests/deterministic/forkexecuid.c \
  tests/unit-tests/process_tests/deterministic/getuid.c \
  tests/unit-tests/process_tests/deterministic/pkru_context_switch.c \
  tests/unit-tests/process_tests/deterministic/pkru_mmap_fixed.c
```

Run the runner itself as root for the UID tests: it executes the native
reference binaries directly, whereas `lind_run` elevates only the Lind runtime.
A native UID assertion failure is therefore not a PKRU or optimization failure.
Use `make lind-boot` to check the optimized runtime; `make lind-debug` installs
the debug runtime at the same `build/lind-boot` path.

### Native MPK interposed fork regression

When a grate forwards `fork`, only the parent resumes the grate handler. The
child must return zero directly to the original cage; it must not execute the
grate's post-fork code or inherit its replacement return value. The runtime
saves a guest-entry continuation for this case and restores the child's
original cage context, including its FS, GS, stack, and protection key.

Run the optimized runtime and the forwarding/replacement regressions in the
development container:

```bash
make lind-boot
cargo test --manifest-path src/lind-boot/Cargo.toml --release guest_fork_return_tests
python3 scripts/test/test_runner.py --target mpk --harness gratetestreport -- \
  --testfiles \
  tests/grate-tests/interposing-calls/fork-with-newret_grate.c \
  tests/grate-tests/interposing-calls/interpose-fork_grate.c
lind-wasm grates/fork-with-newret_grate fork-with-newret
```

The replacement test checks that the parent receives 10 and that its child
exits normally with status zero.

### Native MPK interposed exec regression

When a grate forwards `exec`, the native runtime jumps into the new program
and never returns through the grate dispatch frames. 3i tracks the grate
dispatches of each thread, and the exec path releases their in-flight counts
before the jump; otherwise `cage_finalize` of the grate waits forever and the
test hangs after printing `PASS`.

```bash
make lind-boot
cargo test --manifest-path src/threei/Cargo.toml --lib grate_dispatch_tests
python3 scripts/test/test_runner.py --target mpk --harness gratetestreport -- \
  --testfiles tests/grate-tests/interposing-calls/interpose-exec_grate.c
lind-wasm grates/interpose-exec_grate interpose-exec
```

### Native MPK signal delivery

MPK signal handlers use a supervisor-key alternate stack, which the kernel must
be able to write while guest PKRU denies that key. Upstream Linux gained the
necessary [signal-frame handling](https://github.com/torvalds/linux/commit/70044df250d022572e26cd301bddf75eac1fe50e)
in 6.12; earlier kernels need the corresponding vendor backport. The host
kernel matters even when running inside a container.

On an affected kernel, an asynchronous guest signal can terminate Lind with
`SIGSEGV` before the handler runs. Upgrade the host kernel or install a kernel
with the backport rather than disabling supervisor-key isolation or moving
the signal frame onto guest-writable memory. To check signal delivery in the
development container:

```bash
uname -r
python3 scripts/test/test_runner.py --target mpk --harness wasmtestreport -- \
  --skip-libcpp --testfiles tests/unit-tests/signal_tests/deterministic/alarm.c
```

### RawPOSIX relocated memory regression

```bash
cargo test --manifest-path src/wasmtime/Cargo.toml \
  -p rawposix --features fdtables-dashmaparray --test vmmap64
```

This test registers host memory handlers through 3i and uses different guest
and host bases. It covers fixed and automatically selected mappings,
protection changes on mapped ranges, `PROT_NONE` mappings and unmapped gaps,
initialization-only `MAP_RUNTIME` registration and overlap protection,
unmapping, heap growth/shrink, and shared-memory attachment/detachment,
including the vmmap updates.

### Initial cage lifecycle

The boot launcher selects Wasm or MPK and starts the initial cage through the
same Lind-IF `init_cage` and `create_thread` operations used by exec. Core
first requests a runtime-owned reservation with `do_mmap(..., true)`, then
initializes the vmmap from that reservation and the runtime's guest address
width before `init_cage`. After the runtime has mapped its initial image and
reserved regions, Core chooses a free initial heap location before creating
the thread. It releases the reservation and restores the previous map if
startup fails before the guest thread starts.

```bash
cargo test --manifest-path src/lind-boot/Cargo.toml \
  initial_startup_failure_restores_core_state
cargo test --manifest-path src/wasmtime/Cargo.toml \
  -p lind-runtimes -p wasmtime \
  --features wasmtime/cranelift,wasmtime/gc-drc --test lind_if
```

### LFI Linux runtime and FFI

The opt-in `lfi` feature exposes raw Linux x86-64 bindings and
`lind_runtimes::lind_lfi::LfiRuntime`. Default builds do not require LFI,
and the existing launcher does not automatically select this runtime.

Register a static `LfiRuntime` with `register()` before creating workers.
Core must first create the cage with `RUNTIME_TYPE_LFI`, establish its
resources and IDs, ensure it is alive, and install its 3i handler table. Request
the reservation with `do_mmap(..., true)`, initialize Core's vmmap from the
reservation and `guest_address_bits`, then use Lind-IF `init_cage` to load a verified x86-64 static-PIE image with host argv/envp,
choose the initial heap in Core,
and `create_thread` with zero clone flags and no custom stack/TLS to start
its initial thread asynchronously.

`create_thread` starts only the cage's initial thread. Same-cage pthread clones
are handled by `duplicate_thread`: the runtime copies the active LFI register
context, applies the requested stack/TLS and child return value, and runs each
thread on its own host worker. `terminate_thread` commits that thread to exit at
its next syscall boundary. The LFI syscall handler forwards the Linux x86-64
register arguments to 3i, with the calling cage as target and owner of each
argument. It applies the return value to RAX, or calls `lfi_ctx_exit` after all
3i/handler frames unwind when termination is pending. Each worker calls Core's
`thread_exited` exactly once; only the initial thread records the cage exit
status.
`terminate_cage` (the draft's cage-destruction operation) releases the process
and engines, but returns EBUSY while any worker is active.

Fork, exec staging, signal delivery and LFI grate invocation remain unsupported.
The main thread and clones use LFI core contexts. LFI reserves the sandbox and
allocates its internal engine and context resources; the image segments and
initial stack are mapped through 3i and RawPOSIX, keeping Core's vmmap in sync.
The LFI guard regions are recorded via initialization-only `MAP_RUNTIME` mmap
calls as inaccessible runtime reservations;
guest mapping operations cannot replace or remove them.
The loader supports x86-64 static PIEs whose load segments do not share pages
and whose program headers are mapped. Runtime mapping hooks use LFI's verified
mapping APIs. Shared mappings (including `shmat`) and executable file-backed mappings are rejected
to prevent writable aliases of verified code; executable pages must be anonymous
and transitioned to executable with `mprotect`, not mapped executable directly.
RawPOSIX permits executable `mprotect` only before the cage first enters guest
code; each runtime ends initialization before that entry. This state does not
currently gate `mmap(PROT_EXEC)`.
LFI permits `MAP_FIXED` replacement, but its mapping API may discard the old
mapping on failure. The runtime logs a warning if replacement fails; Core's
vmmap can then be inconsistent with the host mapping. See the
[LFI runtime limitations](../../src/lind-runtimes/src/lind_lfi/README.md).
RawPOSIX holds the vmmap write lock across heap mapping and bookkeeping and
rejects heap growth that overlaps any existing mapping.
Termination cannot interrupt a guest spinning without
syscalls or a blocked host syscall. Registering ordinary RawPOSIX handlers
alone therefore does not provide a complete Linux runtime. Host vectors are
rejected rather than silently truncated if they exceed LFI's 1024
entries/string-byte limits, contain embedded NUL, or exceed the initial
stack's argument budget.

Build LFI with `enable_linux=true`, then provide the directory containing
`liblfi-linux.a` and the matching Linux/core headers. The Linux archive includes
the core library and verifier; do not separately link `liblfi-core.a`.
The build also requires a C compiler, the C++ standard library (`libstdc++`),
and pthread support. Installed headers can use the same directory for both
include variables.

```bash
LFI_LIB_DIR=/home/fredrik/lind/lind-lfi/build/linux \
LFI_INCLUDE_DIR=/home/fredrik/lind/lind-lfi/linux/include \
LFI_CORE_INCLUDE_DIR=/home/fredrik/lind/lind-lfi/core/include \
cargo test --manifest-path src/wasmtime/Cargo.toml \
  -p lind-runtimes -p wasmtime \
  --features lfi,wasmtime/cranelift,wasmtime/gc-drc \
  --test lind_lfi --test lind_lfi_lifecycle

# Existing runtime interface tests without LFI:
cargo test --manifest-path src/wasmtime/Cargo.toml \
  -p lind-runtimes -p wasmtime \
  --features wasmtime/cranelift,wasmtime/gc-drc --test lind_if
```

The standalone workspace test commands explicitly enable Wasmtime's compiler
and GC support because the shared runtime crate also builds the Wasm backend.
When using a container, copy the LFI archive and headers into it (or mount
them) and set the three LFI directories to their paths inside the container.

Tests compare C/Rust public layouts, link every Linux-interface function, and
exercise Linux engine/process lifecycle, core contexts and memory operations,
error reporting, and global-library lifecycle in an isolated process.
Lifecycle tests generate verified minimal static-PIE guests and exercise
startup stack layout, tracked image and stack mappings, verified executable
protection and failure recovery, unmapping, asynchronous creation, same-cage
clones, syscall dispatch, self-exit and external deferred termination.
General guest libc behavior and sandbox library invocation are not tested.

These are unsafe bindings, not ownership wrappers. A process owns its box;
free its contexts before freeing the process. Detach lazily attached host
threads before process teardown. Free processes before their Linux engine,
then free the underlying core engine separately. Global-library teardown must
not race with its users. C invocation macros and direct thread-local variables
are not exposed; `lfi_set_invoke_info` provides the C TLS setter.

## Directory Structure

- `tests/unit-tests/`: Folder containing all `.c` test cases for general testing.
- `tests/grate-tests/`: Folder containing all `.c` test cases for grate testing.
- `expected/`: Directory under each test folder for expected output files.
- `testfiles/`: Extra files needed by tests, copied into Lind FS.

## How to add test cases
To add test cases, a file with .c extension containing c code can be added
to the appropriate folder in the `tests/unit-tests` or `tests/grate-tests` folder.  
During the test suite run, the test case will be picked up and run. Wherever possible each 
test compares the output of running the program in lind and on linux. If these output differ, 
this is considered a failure.

Any compilation or runtime failure on either linux or lind-wasm is considered a failure.

## Unit test suite

### What test suite does

1. **Test Case Collection:** Scans `unit-tests` folder for `.c` files.

2. **Filtering:** Applies include/exclude filters (`--run`, `--skip`, and
   `skip_test_cases.txt`).
3. **Test Execution:** Compiles and executes each test case twice, with native
   gcc and with lind-wasm, and records the output. *(note: gcc is skipped for
   tests with expected output fixture, and for tests with non-deterministic output)*
4. **Comparing Outputs:**  Marks test as successful, if outputs match
   *(note: non-deterministic tests always succeed, if compilation and execution
   succeeds)*
5. **Reporting:** Test results are written to a JSON- and  an HTML-formatted
   report in the current working directory. The reports include a summary of the
   full test run, and status, error type, and output of each test case.

### Error Types

The output will show the total number of test cases, along with counts for
successes, failures, and each of the following error types:

- "Failure_native_compiling": Failed during GCC compiling
- "Failure_native_running": Failed while running GCC compiled binary
- "Native_Segmentation_Fault": Segmentation Fault while running GCC binary
- "Native_Timeout": Timed Out during GCC run
- "Lind_wasm_compiling": Failed during compilation using lind-wasm
- "Lind_wasm_runtime": Failed while running lind-wasm compiled binary
- "Lind_wasm_Segmentation_Fault": Segmentation Fault while running wasm binary
- "Lind_wasm_Timeout": Timed out During Lind Wasm run
- "Output_mismatch": Mismatch in GCC and Wasm outputs
- "Unknown_Failure": Unknown Failure

The outputs are split into deterministic and non-deterministic based on how the
lind-wasm outputs are compared to the native gcc output. 

### Example Combined Usage

```
./scripts/test/harnesses/wasmtestreport.py \
  --generate-html \
  --skip config_tests file_tests \
  --timeout 10 \
  --output results_json \
  --report test_report  
```

This will:

- Skip specified folders
- Use a 10-second timeout
- Save output as `results_json.json`
- Generate a report `test_report.html`

## Grate tests

Grate tests are designed to validate a special feature in lind-wasm: the grate mechanism. The concept of a grate is defined in internal/3i.

Grate tests ensure that the grate–cage interaction model behaves correctly under the expected fork/exec execution semantics.

### Structure of a Grate Test

Each grate test must contain at least two source files:

- A grate file
- A cage file

### Grate tests Format

**Naming Convention**

```sh
<cage_name>.c
<cage_name>_grate.c
```

Example:

```sh
hello.c
hello_grate.c
```

**Test Requirements**

Each grate test must:

- Register the handlers needed by the cage under test
- Determine test success internally
- Exit with EXIT_FAILURE if the test fails
- Exit normally (e.g., EXIT_SUCCESS) on success

Tests are expected to be self-validating.

**Execution Model**

Grate tests must follow the fork/exec model:

- The grate file executes first.
- The grate performs a fork().
- The child process becomes the cage.
- The grate registers the necessary handler(s).
- The child performs exec() to execute the cage file.

### How to Build and Run

**Prerequisite**

Make sure the lind-wasm runtime has already been compiled.

**Step 1 — Compile the Grate**

```sh
lind-clang <cage_name>_grate.c
```

This produces `<cage_name>_grate.cwasm`

**Step 2 — Compile the Cage**

```sh
lind-clang <cage_name>.c
```

This produces `<cage_name>.cwasm`

**Step 3 — Run the Test**

```sh
lind-wasm <cage_name>_grate.cwasm <cage_name>.cwasm
```
