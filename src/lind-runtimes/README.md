# Lind runtimes

## Runtime and Core boundary

Runtimes should interact with Lind-Core through regular `threei::make_syscall`
calls wherever possible, or through the documented Lind-IF interface. Avoid
ad hoc calls into Core and direct mutations of Core data structures such as
`vmmap` from runtime code. Shared syscall behavior in RawPOSIX must remain
runtime-independent.

Runtime-owned mappings can be registered through 3i `mmap` with `MAP_RUNTIME`
during cage initialization. RawPOSIX protects these mappings against guest
replacement, unmapping, and protection changes. The initialization check is
not caller authentication: any caller reaching RawPOSIX during that phase can
request the flag. Runtimes must consume it rather than pass it to host mmap.
Core treats these mappings as opaque: runtimes may change their host mappings
and protections without updating Vmmap and must duplicate their contents at
fork. MPK includes its GS-fork stack arena in the cage reservation and registers
it this way during initial startup and exec.

Fault-tolerant cage-copy helpers use translated host addresses rather than
validating Vmmap entries. They report inaccessible pages as `EFAULT`, but do
not establish cage ownership; a failed write may partially modify memory.
Full ownership/isolation checks for these copies remain unresolved.

The same initialization state also permits `mprotect` requests with `PROT_EXEC`
while loading an image; RawPOSIX rejects them after the cage first enters guest
code. This restriction does not currently apply to `mmap(PROT_EXEC)`.

## Runtime and cage initialization

Boot initializes each runtime with `LindRuntime::init_runtime` and the same
`LindInitRuntimeArgs.cage_manager` before creating cages. Wasm and MPK reject
reinitialization with `EBUSY`; the current LFI implementation has no
runtime-wide initialization. `enable_fpcast`, `wasmtime_backtrace` and
`internal_memory_reservation` configure Wasm; `no_interpose` configures MPK.
The `debug` field is reserved and does not currently change runtime behavior.

Per-image settings travel in `LindInitArgs`: argument and environment vectors,
and optional executable bytes, preload modules and worker stack size. Wasm
requires image options for an initial cage; a staged Wasm exec with no options
inherits the existing configuration, and explicit staged options return
`ENOSYS`. MPK and LFI do not currently use the image options. Wasm keeps its
reservation and prepared image in a runtime-owned per-cage table; handing the
image to a worker transfers ownership, not the guest memory contents.
Each Wasm cage owns a lifecycle lock that serializes initial reservation,
preparation, thread creation and teardown. Removed entries are marked terminated
before removal, so existing handles cannot restart them. The lock does not cover
guest execution or replace thread-exit synchronization.
MPK similarly keeps reservation, startup, and running-image information in a
single per-cage entry. Fork installs a new entry, while exec replaces the image
without replacing the entry and carries the current thread's supervisor state
forward. Termination moves supervisor resources into the terminated state before
releasing the image; the exiting thread hands its supervisor to the reaper.
The lifecycle lock is not held during guest execution.

## Fork limitations

Core owns the fork Vmmap copier; Wasm invokes it after Asyncify unwind, MPK
at GS-fork capture, and LFI after copying box-owned state. A failed mapping
copy rolls back the child; Wasm rewinds the parent with an error. On Linux,
private snapshots use a process-memory descriptor opened before chroot;
failure to open or read it is reported. Private file mappings lose their file
backing, and a private mapping extending beyond EOF causes fork to fail.
Shared mappings retain their backing, including when protected or their
original file descriptor was closed.

LFI can fork while sibling threads are running. The Vmmap lock serializes
mapping changes with the mapping copy, but it does not stop guest memory
writes. MPK separately snapshots and aliases its arena-backed guest stacks
after copying the Vmmap. MPK fork requires GS-rewritten guest code and
libraries, including the loader and libc; unrewritten libraries can fault in
the child. If a Wasm child worker fails to start after the snapshot commits,
the child exits with status 1 instead of leaving the parent waiting.

Eager private copying does not provide Linux copy-on-write semantics: guest
writes during copying can produce a torn snapshot. Host-side writes and file
truncation require separate coordination.

## Completion and shutdown

Boot waits on the shared `LindCageManager`, not on the initially launched
thread. Each runtime reports cage completion only after Core's documented
`thread_exited` operation retires that cage's last thread. Consequently, the
last cage completes when the last guest thread across all runtimes exits.
Boot then performs final RawPOSIX teardown and exits with the last cage's
reported status. Lind-IF startup workers must not terminate the host process with
`exit_group` or wait for other cages themselves. MPK's local readiness channel
only reports startup success or failure to `create_thread`; it is not an
execution-result channel. Similarly, Wasm thread creation waits for the new
thread's Core registration before allowing its creator to resume and possibly
exit, preventing premature cage completion during thread startup.
