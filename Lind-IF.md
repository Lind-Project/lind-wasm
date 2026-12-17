# Lind-IF

Updated discussion draft · 16 November 2026

Lind-IF defines the boundary between Lind and isolation runtimes such as MPK, LFI, and Wasm. It separates runtime-specific execution and memory mechanisms from Lind's service implementation and interposition machinery.

Signatures are illustrative pseudocode, not a finalized ABI.

## 1. Model and conventions

### Cages and threads

- A **cage** represents an isolated address space and associated cage-level state. 
- A **thread** represents an execution context and associated metadata. 
These are separate entities so that cage duplication and thread duplication can be composed.

Thread state includes runtime-specific continuation state; it is not necessarily limited to native CPU registers. 
A thread is always connected to exactly **one cage**. 

The runtime maintains its own cage and thread metadata. This design choice was made to minimize the interaction required between runtime and Lind.
Consequently, each runtime is in charge of duplicating and destroying this metadata at the appropriate times.

### Addresses and identities

- Pointer arguments to `3i::make_syscall` are guest addresses, with the owning cage identified.
- Guest addresses are not assumed to be dereferenceable host pointers. Translation belongs to syscall implementations in grates or RawPOSIX.
- Operations selecting a continuation, such as fork on behalf of another cage, also need an explicit target/source thread identity.
- A host address returned by translation is **not a guarantee of valid or stable access**. The Lind threat model assumes untrasted cages which might pass bogus pointers!

### ABI representation and memory ownership

Syscall implementations in grates and RawPOSIX are expected to use the **target cage's ABI** as input and output.

ABI lookup is performed once when appropriate and its result is reusable by conversion functions and accessors. Repeated local accessor calls should not require repeated ABI lookups which need to enter Lind/the supervisor. 
Developers need to be mindful about the validity of the returned ABI identifier. A cage might exec a program that uses another ABI in parallel to the syscall being handled. 
It is the responsibility of the developer to account for such cases.

### Result conventions

`LindResult<T>` denotes success or failure distinguishing failure cases that directly map to syscall return values such as (ENOENT, ...) and memory fault that require context dependent handling. 
In particular for rt_sigreturn a segfault while accesing cage memory should result in a segfault of the cage rather than EFAULT.


Runtime errors that are not recoverable are expected to panic.
Helper functions might use a simpler return value contract as it is up to their caller to determine how to fault in case of an exception.

```Rust
type LindResult<T> = Result<T, LindError>;

enum LindError {
    MemoryFault(MemoryFaultInfo),
    Other(Errno),
}

struct MemoryFaultInfo {
    address: GuestAddress,
    cause: MemoryFaultCause,
}

enum MemoryFaultCause {
    Unmapped,
    PermissionDenied,
    // Extend as needed.
}
```

### Helper Types

```Rust

type GuestAddress   = u64;
type HostAddress    = u64;
type CageId         = u64;
type ThreadId       = u32;
type RuntimeId      = u64;



```

## 2. Lind → Runtime: discovery and address translation

```Rust
BelongsToRuntime(exePath: str) -> LindResult<bool>

GetHostAddress(cageId: CageId, guestAddress: GuestAddress)
    -> LindResult<HostAddress>

GetGuestAddress(cageId: CageId, hostAddress: HostAddress)
    -> LindResult<GuestAddress>

GetCageABI(cageId: CageId) -> LindResult<AbiDescriptor>
```

`BelongsToRuntime` checks whether an executable can be handled by the runtime. It is out of scope for Lind-IF to define what to do if two runtimes can execute an executable. This is likelz up to the administrator of the system.

`GetHostAddress` translates an address belonging to the specified cage. The runtime is expected to be a dumb shim between Lind's Vmmap and the actual systems page tables. 
It is used by system call handlers, copy_data_between_cages and the vmmap. The caller is expected to perform boundary checks before calling this function. 

`GetGuestAddress` translates a host address to an address belonging to the specified cage. It is used by system call handlers, copy_data_between_cages and the vmmap. The caller is expected to perform boundary checks before calling this function. 

`GetCageABI` is a discovery operation. It is expected to fail with Syscall(-ENOENT) if the cage does not exist in the runtimes records.

`SupportsInterruptibleWait` reports whether a blocking Core wait can be
interrupted for pending guest signals. Runtimes without that capability keep
waiting until the waited-for event occurs.

## 3. ABI conversion and optional accessors

Runtime/ABI providers supply conversions for structures used by the supported syscalls. RawPOSIX uses these to interpret inputs and construct outputs. 
These functions are to be made available to grates through a library.

```Rust
GetRuntimeXYZfromLindXYZ(
    abi: AbiDescriptor,
    in_ptr: const LindXYZ*,
    out_ptr: LocalBuffer
) -> LindResult<>

GetLindXYZfromRuntimeXYZ(
    abi: AbiDescriptor,
    in_ptr: ConstLocalBuffer,
    out_ptr: LindXYZ*
) -> LindResult<>
```

Here, both input and output pointers are expected to be accessible from the the current context: supervisor memory for a supervisor-side conversion, or the grate's own memory for a grate-side conversion. 
Grates trying to access data inside a child cage need to perform copy_data_between_cages first. 
**These functions must handle bogus pointers.**.
They might implement this fault tolerance themselves or use Lind-toolkit's helpers (similar to Linux' copy_from_user): 

```Rust
unsafe extern "C" {
    fn copy_from_untrusted_asm(dst: *mut u8, src_addr: usize, len: usize) -> i32;
    fn copy_to_untrusted_asm(dst_addr: usize, src: *const u8, len: usize) -> i32;
}
```

Providers may offer field accessors to avoid back and forth conversions of whole structures and the large temporary allocations they entail:

```Rust
SetIovecBase(
    abi: AbiDescriptor,
    iovec: LocalBuffer,
    index: unsigned,
    newGuestAddress: LocalBuffer
) -> LindResult<>
```

For a structure in another cage, a convenience operation can combine ownership-aware memory access with the accessor:

```Rust
// Provisional wrapper; not necessarily a separate runtime primitive.
SetGuestIovecBase(
    abi: AbiDescriptor,
    ownerCageId: CageId,
    iovecAddress: GuestAddress,
    index: unsigned,
    newGuestAddress: GuestAddress
) -> LindResult<>
```
For the cross cage accessors it is expected that they use copy_data_between_cages to access memory in another cage.

## 4. Lind → Runtime: cage lifecycle

```Rust
InitRuntime(args: LindInitRuntimeArgs) -> LindResult<()>

InitCage(
    cageId: CageId,
    exePath: str,
    initArgs: LindInitArgs,
    isStaging: bool
) -> LindResult<()>

ApplyStagingCage(stagingId: CageId, targetCageId: CageId, commit: ExecCommit) -> LindResult<()>

DuplicateCage(cageId: CageId, newCageId: CageId, copier: VmmapCopier) -> LindResult<()>

TerminateCage(cageId: CageId) -> LindResult<>
```

### InitRuntime

Initialize runtime-wide facilities before reserving cage memory. Boot passes
the same cage manager to every runtime, along with runtime-wide configuration.
The Wasm and MPK implementations reject repeated initialization with `EBUSY`.
The LFI implementation currently needs no runtime-wide setup.

### InitCage

Initialize a new cage image without creating an initial guest thread. For an
initial cage, Core creates the cage record, associates its runtime, reserves
the address space using `DoMmap(..., isReservation = true)`, and initializes
the vmmap before calling `InitCage`. No pre-reserved `memStart`/`memLength` is
passed in the initialization arguments. Cage address-space changes during
loading go through Lind/3i.

`LindInitArgs` carries argument and environment vectors plus optional
image-specific executable bytes, preloads, and worker stack size. Any user
pointers passed as part of this struct carry their owning cage ID. Initial
Wasm cages require image options; a staged Wasm exec without options inherits
the existing configuration, while explicitly supplied staged options are not
implemented.

`isStaging = true` prepares an image for exec under an internal identity. Staging is not a waitable process, cannot execute guest code or publish child relationships, and cannot replace target resources during preparation. `InitCage` does not replace an existing live image in place; exec uses `ApplyStagingCage`.

### ApplyStagingCage and exec

This operation is restricted to Core's exec transaction, not a general cage rename. Core coordinates both providers for cross-runtime exec; the destination runtime must not destroy the source runtime's metadata.

1. Prepare staging with `InitCage(..., isStaging = true)`, then create its initial thread with asynchronous `CreateThread`. Ensure the destination runtime's execution service is ready. The cage's staging property prevents the thread from executing.
2. Serialize lifecycle and handler-registration changes, check that no registered handler code will be invalidated, and synchronously stop the target execution without stopping the host worker.
3. Apply the replacement while preserving the target cage identity, parent/wait relationships, intended resources, and valid external 3i assignments. Apply Linux exec resource rules, destroy sibling execution, bind the prepared replacement thread to the retained guest identity, and invalidate old guest continuations.
4. As part of `ApplyStagingCage`, clear staging only once the final identity/resources are published, old guest execution cannot resume, and remaining supervisor cleanup cannot interfere with the replacement. Synchronize this transition with worker wakeup, subject to logical stop/signal state. Full old handler/3i unwind need not finish before the replacement runs if these conditions hold. Success never returns to the old guest continuation.

`ExecCommit` is a Core-owned, one-shot `FnOnce() + Send + Sync` callback. The
runtime invokes it exactly once after the old image can no longer resume and
before the replacement starts, or drops it uncalled on pre-commit failure. It
resets Core's exec state, including close-on-exec descriptors, signal
dispositions and Vmmap metadata. Wasm invokes it after Asyncify unwinds; MPK
invokes it after tearing down the old image.

The point of no return is the first irreversible change that makes old execution unrecoverable, including destruction of sibling execution, not just the final identity swap. Perform fallible preparation before that boundary where possible. Failure before it discards staging and preserves the old program; failure afterwards terminates the cage rather than returning an errno to dead execution. The apply result must distinguish those cases; its exact representation remains open.

Reject exec before commit if it would invalidate any registered handler entry, including incoming and self-registrations, even for same-runtime exec. Preserve valid assignments to surviving external grates. The proposed rejection errno is `EBUSY`; final error and apply signatures remain to be ratified.

For A -> B exec, A's worker completes the handoff and returns to A's service loop; B's own worker runs the replacement image. Do not nest B's scheduler on A's worker. This works when B was idle or A loses its last guest thread. Deferred old-image cleanup must be safe once B starts; shared backing/code referenced by descendants must remain alive.

### DuplicateCage

Duplicate the cage-level state covered by the runtime's responsibilities. Thread duplication is modeled separately.
Prepare destination runtime metadata and mappings without creating a thread. Preserve private contents and shared backing identity as in Linux.

Core passes a single-use `VmmapCopier`. At the runtime's actual capture point,
the runtime calls `copier.copy()` exactly once; it must not access the Vmmap
itself. Core holds the parent Vmmap lock while it invokes
`DoDuplicateMapping` for each ordinary entry, then publishes matching child metadata only
after all mappings succeed. The hook must not re-enter the source Vmmap.
Core copies `MAP_RUNTIME` reservation metadata but not its contents. The runtime
separately duplicates that content and its other state (such as LFI pinned
mappings or MPK supervisor and arena stacks). If copying fails, do not release the child;
discard the copier so Core can roll back the reserved child.

Core's fault-tolerant cage-copy helpers translate addresses and report host
access faults as `EFAULT`, without checking Vmmap entries or their protection
metadata. Fault tolerance does not establish that the address belongs to the
cage; enforcing ownership and isolation remains a separate requirement. A
failed write may have copied a prefix before the fault.

The destination cage's memory does not have to be materialized when `DuplicateCage` returns. The runtime may realize it at any later point that suits its capture mechanism (for example, after an Asyncify unwind of the source thread), provided it is complete before the destination memory may first be observed (see "Destination memory availability" in section 5). The source contents captured must be those at the point the selected thread was captured. Ordinary fork does not require Core to stop sibling threads or drain their syscalls, nor does it promise an application-consistent multi-location snapshot during concurrent writes. Runtime copying and mapping access must nevertheless remain supervisor-safe.

For fork on behalf of an independently running target, Core must arrange selected-thread stop/capture before duplication, preserving any pre-existing logical stop state. The thread-only stop extension remains to be specified separately from cage-wide SIGSTOP. The caller must exclude conflicting supervisor writes; stopping guest execution does not drain those writes.

This operation alone does not define a complete POSIX fork. Fork requires the appropriate selected continuation, child/parent return values, resource inheritance, and required memory side effects.

### TerminateCage

Terminate execution associated with the cage.
It is a synchrnous function that should only return once the cage has been torn down or an error occurred.
The runtime is expected to release all the metadata maintained for the cage. 

## 5. Lind → Runtime: thread lifecycle

```Rust
CreateThread(
    cageId: CageId,
    threadId: ThreadId,
    args: LindCloneArgs
) -> LindResult<>

// Provisional signature: exact continuation and identity fields are open.
DuplicateThread(
    sourceCageId: CageId,
    sourceThreadId: ThreadId,
    destinationCageId: CageId,
    newThreadId: ThreadId,
    args: LindThreadDuplicateArgs
) -> LindResult<>

TerminateThread(cageId: CageId, threadId: ThreadId, status: i32) -> LindResult<>
```

### Runtime execution services

Each registered runtime instance has an execution service backed by at least one host thread of its own. Runtime initialization establishes the service. Workers sleep when there is no runnable work and wake when work becomes eligible, including the first launch or incoming cross-runtime exec. Workers may start eagerly or lazily, but startup failures must be reported before committing guest execution. An idle service remains available until coordinated shutdown.

The runtime may use additional host workers, native guest threads, or green threads. There is no top-level scheduler multiplexing runtimes, and a cross-runtime exec must not nest one runtime's scheduler inside another. Scheduler progress, blocking syscalls, and synchronous cross-runtime 3i waits are runtime-developer responsibilities. Lind-IF does not prescribe worker pools, blocking-call offload, or green-thread suspension as the solution.

### CreateThread and execution eligibility

`CreateThread` completes runtime-specific initialization, registers an initial guest thread from a prepared image, and makes it immediately schedulable, subject to the cage's staging and logical stop state. It returns success or a setup error without waiting for guest execution or exit. For a non-staging, non-stopped cage, guest execution may begin before `CreateThread` returns; the thread may even have exited by then. `LindCloneArgs` remains provisional and must be reviewed for initial-image entry requirements.

At initial launch, Core must establish IDs, resources, routing, publication, and lifetime accounting before calling `CreateThread`. There is no post-return setup window. A creation error must leave no runnable thread and must clean up partial runtime setup so Core can roll back its pre-created records.

During exec, the staging property prevents execution even after `CreateThread` succeeds. `ApplyStagingCage` removes that restriction when the replacement is safe to run, synchronizing publication and worker wakeup. Logical SIGSTOP still takes precedence. No separate initial-thread submission, activation, or public `StartThread` operation is needed; the runtime schedules runnable work.

### DuplicateThread and clone

`DuplicateThread` is introduced to separate execution-context duplication from address-space duplication. `LindThreadDuplicateArgs` describes the selected continuation and the adjustments the runtime must apply to the new thread. Its continuation, stack and TLS fields are still unresolved, but it carries the parent- and child-side memory side effects of clone:

```Rust
struct LindThreadDuplicateArgs {
    mode: ThreadDuplicateMode,          // syscall fork, pthread clone, raw interrupted
    clone_args: UserPtr,                // provisional continuation/stack/TLS input
    // CLONE_PARENT_SETTID: guest address in the source cage's memory.
    // CLONE_CHILD_SETTID: guest address in the destination cage's memory.
    // Both receive newThreadId (the child PID for fork).
    set_parent_tid: Option<GuestAddress>,
    set_child_tid: Option<GuestAddress>,
    // Syscall results of the source and new continuations (fork: child PID
    // and 0; pthread clone: newThreadId and 0). Ignored for raw interrupted.
    parent_result: SyscallResult,
    child_result: SyscallResult,
}
```

Core allocates thread IDs. `newThreadId` is a fresh ID in the destination cage for a pthread clone and the initial thread ID for fork. IDs are unique within a cage image and are reused only after exec. The runtime resumes the source continuation with `parent_result` and the new continuation with `child_result`; it does not choose either value. A runtime whose parent continuation returns through the calling handler may leave the parent result to Core's handler return.

The runtime attempts the `set_parent_tid` store into the source cage after it has captured the child memory snapshot (when one is made) and before the parent continuation can first execute guest code again. It attempts the `set_child_tid` store into the destination cage before the child continuation can first execute guest code. Following Linux (`kernel_clone` and `schedule_tail`), faults on either store are ignored: they neither fail `DuplicateThread` nor kill the child. Core supplies the requested addresses and child ID; the runtime owns both stores because it controls when the child snapshot is taken and when either continuation is released.

`LindCloneArgs` likewise needs a sufficiency review rather than being assumed to cover all clone behavior. Any user pointers passed in `LindCloneArgs` or `LindThreadDuplicateArgs` are passed together with the cage ID they belong to; `set_parent_tid` always refers to the source cage and `set_child_tid` to the destination cage.

For syscall fork/clone, `DuplicateThread` completes runtime-specific continuation, stack/TLS/context setup and scheduler registration before returning. The new continuation may be registered in a held state whose runtime-internal construction (for example, the child's execution context and memory) is completed later, as long as the child snapshot is taken before the `set_parent_tid` attempt, and each requested store is attempted before its corresponding continuation becomes runnable. Faults on those stores are ignored as described above. A deferred snapshot failure before either continuation is released rolls back the child and resumes the parent with an error; failures after commit are reported as a child fault/exit. Both parent and child guest continuations remain held until the calling syscall handler unwinds through 3i to the runtime scheduling point. The supervisor may continue Core work during this interval; neither guest continuation may re-enter guest execution.

A conceptual ordinary-fork composition is:

1. Duplicate the required cage-level state.
2. Duplicate the selected source thread into the child cage's initial thread, with `child_result` zero, holding both continuations.
3. Core passes the child ID, the results (`parent_result` the child PID) and any requested parent-/child-TID addresses to the runtime in `LindThreadDuplicateArgs`, records clear-TID state, and completes bookkeeping/publication before handler/3i unwind. At the runtime scheduling point, after taking the child snapshot, the runtime attempts the parent-TID store in the source cage and the child-TID store in the destination cage.
4. At the runtime scheduling point after unwind, make eligible continuations runnable in either order, subject to logical stop state. No SIGCONT is needed merely to start a duplicated child.

The current libc pthread ABI also uses `DuplicateThread`, but omits `DuplicateCage`: Core allocates `newThreadId` (also `parent_result`); resume libc's child-clone continuation with `child_result` zero, the supplied guest stack, and newly initialized TLS. Do not snapshot cage memory or inherit the parent's TLS contents as the child's TLS. `CreateThread` instead constructs an initial context from a prepared image; replacing the clone path with an explicit entry thunk would require a libc/runtime ABI change.

Raw asynchronous on-behalf-of duplication is a distinct mode: capture the selected interrupted guest continuation and inject no fork return values into source or child. The requester receives its result separately. Saved continuation representation stays runtime-local; unsupported interruption/capture must fail explicitly.

### Destination memory availability

Because `DuplicateCage` may defer materializing the destination memory, the following rules apply to a freshly duplicated cage:

1. No Lind component (Core, RawPOSIX, a grate, or another runtime) may access the destination cage's memory, through `GetHostAddress` or otherwise, before the clone/fork syscall that created it has returned through 3i to the source runtime's scheduling point. In particular, an interposing grate's fork handler must not touch child memory before it returns.
2. The runtime must have materialized the destination memory before any access permitted by rule 1 can take place. It must attempt the `set_parent_tid` store only after taking the child snapshot, and before the parent continuation becomes runnable; it must attempt the `set_child_tid` store before the child continuation becomes runnable. A runtime may meet these requirements by completing materialization and both stores before releasing either continuation, or by blocking access and execution until the relevant work completes.

For shared-VM clone (the pthread profile) the destination cage is the source cage, so there is no separate child snapshot. The runtime attempts both requested stores before releasing either continuation; both addresses refer to the shared cage memory.

Lind-Core is expected to manage identifier namespaces, sharing flags, clear-TID and futex wake behavior on exit, ordering, and rollback. Requested parent- and child-space TID writes are passed to the runtime in `LindThreadDuplicateArgs` as described above.

TLS setup and stack setup is to be handled by the runtime as it depends on the runtime specific libc and threading implementation.

### Completion and teardown

Core owns execution-wide lifetime accounting across all runtimes. The launcher waits separately through Core until all threads in all cages belonging to the managed execution have exited, retaining the root cage's final result. Neither `CreateThread` nor an idle runtime queue indicates execution completion. Cross-runtime exec transfers execution ownership without transiently reporting the cage dead.

`status` is the thread's exit value; for the cage's last thread it is the runtime's host exit code. The process-level status observed by `wait` is recorded in Core (exit_group). `TerminateThread` on the calling thread always returns. On success the thread is committed to exit: the caller only unwinds (for a syscall, back through 3i), and any syscall result is discarded. The runtime delivers no further signals to the thread and must not let it execute guest code again. It retires the thread at its next scheduling point, i.e. once the calling handler has returned to the runtime, so locks, guards and in-flight accounting on the call path are released first. If the exit was issued on the cage's behalf through an interposing grate, that point follows the grate handler's return. Terminating another thread completes asynchronously at that thread's next scheduling point.

Each exit is accounted exactly once through Core's `ThreadExited` (section 8). The runtime calls it after retiring a thread that `TerminateThread` committed to exit or that faulted, from a context that no longer uses the thread's guest or handler stack. Core then removes the thread. For the cage's last thread, Core waits for in-flight grate calls into the cage, calls `TerminateCage` and finalizes the cage. Core maintains alive/dead accounting and logical stop state, not runtime scheduler states. Shutdown must not join its own worker or reclaim an active stack. Self-exit must transfer control safely rather than wait for itself.

## 6. Lind → Runtime: signals and handler invocation

```Rust
NotifySignal(
    cageId: CageId,
    threadId: ThreadId
) -> LindResult<>

RunHandler(cageId: CageId, ...)
    -> LindResult<HandlerReturn>
```

Core (Lind-Core/cage) is the authority over signals: it accepts and queues them, tracks masks and dispositions, and selects the thread that should observe them. Core calls `NotifySignal` on the runtime executing the cage whenever it queues a new signal, including one that is currently blocked, and again whenever a queued signal may have become deliverable (it is unblocked, or pending across exec). `NotifySignal` only notifies; it must neither dequeue nor deliver synchronously, and it may be called repeatedly for the same pending signal. The runtime must consult Core's bookkeeping and must not deliver blocked signals or disturb the thread for them (for example by interrupting a blocked host call). Once a signal is deliverable, the runtime must make the selected thread obtain it from Core (`lind_get_first_signal` and related helpers) and deliver it, including when the thread is blocked in a host call. Runtimes register themselves with Core at boot, keyed by runtime type, so Core does not depend on runtime implementations.

The current Core signal helpers include `lind_signal_init_native`, which
registers a thread's atomic epoch and retains it until thread retirement,
with an explicit indication of whether host SIGUSR2 may safely interrupt it;
`signal_epoch_refresh_thread`, which marks and wakes a thread only for an
unblocked pending signal, and `signal_epoch_reset_if_no_pending`, which clears
the main thread's signal epoch after delivery without clearing a kill. Refresh
and reset serialize with signal enqueueing; native atomic epochs also prevent
a concurrent kill from being overwritten. `signal_interrupt_thread` may
additionally interrupt a host syscall when the runtime has installed a safe
host signal handler. Waitpid currently checks only the main thread's epoch.
For runtimes that resume handlers through guest frames, `lind_take_signal`
returns the handler and saved signal mask, and `lind_restore_signal_mask`
restores that mask when the frame returns. `epoch_kill_all` marks siblings and
wakes condition-variable waits, sending host SIGUSR2 only to registrations
that permit it.

Different runtime-specific signal implementations are permitted, subject to this contract:

- Cage-directed SIGSTOP is synchronous: once the stop is reported as successful, all guest execution in the cage has halted, including threads executing handlers there. New entries and returns to guest code remain blocked until continuation is authorized. How Core waits for this halt on top of `NotifySignal` is still open.
- Core tracks logical stop state and serializes signal effects with lifecycle operations. STOP -> STOP -> CONT is non-counting and permits execution. Fork/rollback must preserve a pre-existing stop and must not overwrite a newer signal effect.
- Other signals follow Linux-like acceptance/delivery semantics; success need not mean delivery has completed. Ordinary process/thread targeting and a distinct thread-only stop extension still need precise conventions.
- Self-stop transfers control to the supervisor/runtime driver. Never implement virtual-cage stop by sending host SIGSTOP to the current host thread or stopping the Wasmtime process. Unrelated cages and the supervisor must remain able to progress, including when executable mappings are shared.

Signal information obtained from Core keeps the existing convention: any user pointers in it are passed together with the cage id they belong to.

`RunHandler` invokes a handler synchronously: an ordinary successful invocation completes with its return value. It takes all the arguments used to call into a grate in threei.

If a handler forks, the child must be prevented from returning into the original calling cage through the inherited handler invocation. The user is responsible for arranging valid behavior in the child; enforcing the forbidden return remains a runtime obligation.

Single-thread exit inside an active handler fails explicitly. Reject exit-group while incoming handler registrations still depend on the cage (proposed errno `EBUSY`). A handler intentionally terminating service must first kill its caller and remove or redirect dependent registrations; killing a caller suspended on that handler must not wait for the handler's own return. Forced kill/fatal fault must still terminate, invalidate dependent routing, and unwind affected invocations exactly once. Precise forced-fault propagation remains open; silently hanging is not the default.

## 7. Lind → Runtime: memory mappings

```Rust
DoMmap(cageId: CageId, args: LindMmapArgs, isReservation: bool)
    -> LindResult<HostAddress>

DoMprotect(cageId: CageId, args: LindMprotectArgs) -> LindResult<>

DoMunmap(cageId: CageId, args: LindMunmapArgs) -> LindResult<>

DoDuplicateMapping(args: LindDuplicateMappingArgs) -> LindResult<>
```

These operations make the requested mapping changes effective for the cage using the runtime's isolation mechanism. Address fields referring to cage memory use **host addreses**. Backing objects refer to host objects.

`isReservation = true` is a supervisor-controlled bootstrap request for guest-address-space backing. Establish runtime metadata first; this path must not require already initialized guest-to-host translation. The returned base initializes the Vmmap. Subsequent ordinary guest mappings use `false`. Runtime-private alignment, guards, pkeys, and fork arenas remain backend details.

During image initialization a runtime may reserve a range through 3i `mmap`
with `MAP_RUNTIME`. Core protects it from guest mapping operations but treats
its contents and protections as opaque: the runtime may change them without
updating the Vmmap and must reproduce them when duplicating the cage.
The runtime consumes this flag rather than passing it to host `mmap`.
Initialization gating is not caller authentication.

Ordinary operations follow host mmap/mprotect/munmap effects within authorized cage ranges while preserving isolation and the runtime's reservation. Define permitted reservation flags, alignment/overflow handling, cleanup, and backing ownership; unmap must not accidentally release reservations or shared regions still referenced by descendants. A reservation is not an unrestricted guest mmap option.

`DoDuplicateMapping` receives source and destination cage IDs and host
addresses, length, protection, and mapping flags. It duplicates that range
into the reserved destination, preserving private contents and shared backing
identity without changing source protections. Return an error if this cannot
be done; Core discards the partially constructed child. The hook is called
under Core's parent Vmmap lock and must not acquire or mutate that Vmmap.

VM analogy: arrange the relevant guest/host mappings and metadata so the requested memory operation takes effect. The interface specifies the intended effect, not a mandatory host syscall implementation.



## 8. Runtime → Lind-Core: service requests

```text
3i::make_syscall(
    callerCageId,
    targetCageId,
    targetThreadId,
    syscallNumber,
    argumentsWithOwnerCageIds
) -> SyscallResult
```

This abbreviated signature preserves the existing 3i cage/argument convention and adds an explicit target thread ID; it does not introduce a public `CallContext`. Its logical information must distinguish:

- the caller;
- the cage on whose behalf the request executes;
- the relevant target/source thread when the operation selects execution state;
- each argument value and, for pointers, its owning cage.

Pointer values remain guest addresses. The runtime or guest libc is not required by this contract to translate them to host pointers before dispatch.

Lifecycle completion is a direct callback rather than a 3i request. Core registers its implementation at boot, before any cage runs, just as runtimes register with Core:

```Rust
ThreadExited(cageId: CageId, threadId: ThreadId) -> bool
```

`ThreadExited` reports a retired thread as described in section 5 (Completion and teardown) and returns whether it was the cage's last thread. For the last thread, Core has called `TerminateCage` and finalized the cage before it returns. It must not be called on the thread's guest or handler stack.

Core reserves the child's address space and clones the Vmmap onto that
reservation before `DuplicateCage`. Reservation only claims the address
range; runtimes may defer construction until the scheduling point.
The source mappings and writes must remain synchronized during duplication.

In particular, a request to fork on behalf of another cage must preserve the target thread through forwarding rather than substitute the grate's current thread. Runtime-local capture distinguishes a syscall-return continuation from raw interrupted execution; identifying the target alone does not provide capture.

Exit and fault accounting goes through `ThreadExited`; no other lifecycle-state notification is required. Runtime scheduling state and continuation representation stay private.

## 9. Candidate safety layer above Lind-IF

The following are candidate convenience operations rather than settled mandatory Lind-IF functions:

```text
CopyFromGuest(sourceCage, sourceAddress, localDestination, length)
CopyToGuest(destinationCage, destinationAddress, localSource, length)
AccessGuestMemory(cageId, address, length, accessMode)
```

The intended layer provides safe reads and writes of guest memory, including fault containment. A direct-access operation may return a guard or equivalent scoped access object; that design is unresolved.

The layer must be supported by sufficient runtime guarantees. Bounds checks alone do not settle concurrent mapping changes or access faults. Mapping validity and stability of guest-controlled contents are distinct concerns.

## 10. Status

This draft records the accepted scheduling/lifecycle direction: per-runtime execution services, asynchronous immediately schedulable thread creation subject to staging and logical stop, a distinct clone handler/3i-unwind barrier, Core-wide lifetime accounting, synchronous cage stop, and staged exec. Thread-only stop targeting, duplication arguments, post-commit apply-error representation, safe-access guarantees, ABI-cache validity, and forced-fault policy remain open. Resolve these against the [implementation plan](./Lind-IF-Impl-Plan.md) before treating Lind-IF as a complete runtime contract.
