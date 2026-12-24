//! Rust representation of the draft Lind-IF.
//!
//! The signatures and several argument types are provisional, not a stable ABI.
//! See `Lind-IF.md` for the lifecycle, memory, signal, and error-handling
//! contracts. This crate depends only on `sysdefs`, so Core (`cage`) can hold
//! registered runtimes without depending on their implementations.

pub use sysdefs::constants::Errno;
mod lifecycle;
pub use lifecycle::LindCageManager;

use std::sync::OnceLock;

pub type GuestAddress = u64;
pub type HostAddress = u64;
pub type CageId = u64;
pub type ThreadId = u32;
pub type RuntimeId = u64;

pub type LindResult<T> = Result<T, LindError>;

/// How guest syscall pointer arguments are translated to host addresses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SyscallPointerTranslation {
    AlreadyHost,
    GuestBaseOffset,
    Low32Offset,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LindError {
    MemoryFault(MemoryFaultInfo),
    Other(Errno),
}

impl LindError {
    /// Convert a negative errno return value (unknown values become EAGAIN).
    pub fn from_errno_return(ret: i32) -> Self {
        LindError::Other(Errno::from_discriminant(-ret).unwrap_or(Errno::EAGAIN))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryFaultInfo {
    pub address: GuestAddress,
    pub cause: MemoryFaultCause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryFaultCause {
    Unmapped,
    PermissionDenied,
}

/// A guest pointer and the cage that owns the pointed-to memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserPtr {
    pub address: GuestAddress,
    pub cage_id: CageId,
}

/// Selects the target cage's ABI, independently of the pointer owner's cage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AbiDescriptor {
    Wasm32,
    LinuxX86_64,
}

/// A buffer in the current context. Its address may still be untrusted.
#[derive(Debug, Clone, Copy)]
pub struct LocalBuffer {
    pub address: *mut u8,
    pub len: usize,
}

/// A read-only buffer in the current context. Its address may still be untrusted.
#[derive(Debug, Clone, Copy)]
pub struct ConstLocalBuffer {
    pub address: *const u8,
    pub len: usize,
}

/// Structure-specific versions of GetRuntimeXYZfromLindXYZ and its inverse.
/// Implementations must contain faults from invalid local pointers; raw pointers
/// must not be turned into Rust references before they are safely copied.
pub trait LindAbiConversion<T> {
    fn get_runtime_from_lind(
        &self,
        abi: AbiDescriptor,
        input: *const T,
        output: LocalBuffer,
    ) -> LindResult<()>;

    fn get_lind_from_runtime(
        &self,
        abi: AbiDescriptor,
        input: ConstLocalBuffer,
        output: *mut T,
    ) -> LindResult<()>;
}

/// Optional iovec accessors. The guest variant must use cross-cage copying.
pub trait LindIovecAccess {
    fn set_iovec_base(
        &self,
        abi: AbiDescriptor,
        iovec: LocalBuffer,
        index: usize,
        new_guest_address: GuestAddress,
    ) -> LindResult<()>;

    fn set_guest_iovec_base(
        &self,
        abi: AbiDescriptor,
        owner_cage_id: CageId,
        iovec_address: GuestAddress,
        index: usize,
        new_guest_address: GuestAddress,
    ) -> LindResult<()>;
}

//TODO: Define accessors for other struct types such as stat etc.

/// Provisional source of an argument or environment vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LindArgVec {
    Host(Vec<Vec<u8>>),
    Guest(UserPtr),
}

/// Runtime-wide configuration, applied before reserving any cage memory.
/// Fields not used by a particular runtime are ignored.
#[derive(Debug, Clone)]
pub struct LindInitRuntimeArgs {
    /// Shared across all runtimes in this Lind instance.
    pub cage_manager: std::sync::Arc<LindCageManager>,
    /// Reserved; runtimes do not currently use this field.
    pub debug: bool,
    pub enable_fpcast: bool,
    pub wasmtime_backtrace: bool,
    pub no_interpose: bool,
    pub internal_memory_reservation: u64,
}

/// Optional image-specific configuration. Wasm staged exec without options
/// retains the executing cage's existing configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LindImageOptions {
    /// In-memory executable bytes, when supplied instead of a file.
    pub executable_bytes: Option<Vec<u8>>,
    /// Modules to preload into the new image, as (import name, path).
    pub preloads: Vec<(String, std::path::PathBuf)>,
    /// Host stack size used for the cage's runtime worker threads.
    pub thread_stack_size: usize,
}

/// Arguments and image-specific options for initializing a cage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LindInitArgs {
    pub argv: LindArgVec,
    pub envp: LindArgVec,
    pub options: Option<LindImageOptions>,
}

/// Provisional initial-thread arguments; the initial-entry requirements remain open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindCloneArgs {
    pub flags: u64,
    pub stack: Option<UserPtr>,
    pub tls: Option<UserPtr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadDuplicateMode {
    SyscallFork,
    PthreadClone,
    RawInterrupted, //WHAT is this?
}

/// Provisional continuation input and clone TID-store requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindThreadDuplicateArgs {
    pub mode: ThreadDuplicateMode,
    pub clone_args: UserPtr,
    /// CLONE_PARENT_SETTID address in the source cage.
    pub set_parent_tid: Option<GuestAddress>,
    /// CLONE_CHILD_SETTID address in the destination cage.
    pub set_child_tid: Option<GuestAddress>,
    /// Result of the source continuation's syscall (fork: the child cage ID;
    /// thread clone: the new thread ID). Ignored for `RawInterrupted`.
    pub parent_result: SyscallResult,
    /// Result of the new thread's syscall continuation (0 for fork and
    /// thread clone). Ignored for `RawInterrupted`.
    pub child_result: SyscallResult,
}

/// The existing 3i argument convention pairs each value with an owner cage ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindSyscallArg {
    pub value: u64,
    pub owner_cage_id: CageId,
}

/// The handler entry and six arguments from the 3i trampoline convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindHandlerCall {
    pub handler: u64,
    pub args: [LindSyscallArg; 6],
}

impl LindHandlerCall {
    /// Convert legacy 3i argument pairs without translating or reassigning them.
    pub fn from_3i(handler: u64, args: [(u64, CageId); 6]) -> Self {
        Self {
            handler,
            args: args.map(|(value, owner_cage_id)| LindSyscallArg {
                value,
                owner_cage_id,
            }),
        }
    }
}

pub type HandlerReturn = i64;
pub type SyscallResult = i64;

/// Mapping addresses are host addresses and `fd` is a host backing object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindMmapArgs {
    pub address: HostAddress,
    pub length: u64,
    pub prot: i32,
    pub flags: i32,
    pub fd: i32,
    pub offset: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindMprotectArgs {
    pub address: HostAddress,
    pub length: u64,
    pub prot: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindMunmapArgs {
    pub address: HostAddress,
    pub length: u64,
}

/// One mapping to duplicate into a reserved child address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LindDuplicateMappingArgs {
    pub source_cage_id: CageId,
    pub source_address: HostAddress,
    pub destination_cage_id: CageId,
    pub destination_address: HostAddress,
    pub length: u64,
    pub prot: i32,
    pub flags: i32,
}

/// Core-owned fork memory snapshot. Call once at the runtime's capture point.
pub trait VmmapCopier: Send + Sync {
    fn copy(&self) -> LindResult<()>;
}

/// Core-owned exec cleanup, consumed once the old image cannot be resumed.
pub type ExecCommit = Box<dyn FnOnce() + Send + Sync + 'static>;

/// Outcome of a cross-runtime exec handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecHandoffResult {
    /// Another runtime now owns the cage and runs its new image. The calling
    /// runtime makes no further Core or cage-manager calls for the cage.
    HandedOff,
    /// The replacement failed past the point of no return. Core retired the
    /// calling thread and finalized the cage; the runtime only reports the
    /// cage exit with this status to its cage manager.
    Exited(i32),
}

/// Core-owned continuation of a cross-runtime exec. Called once, with the
/// thread ID of the execing thread, after the source runtime released the
/// cage's image.
pub type ExecHandoff = Box<dyn FnOnce(ThreadId) -> ExecHandoffResult + Send + 'static>;

/// The Lind-to-runtime boundary. Memory operations are wired through the
/// temporary 3i shims; the remaining operations are still provisional.
pub trait LindRuntime: Send + Sync {
    /// Initialize runtime-wide facilities before reserving cage memory.
    /// Implementations may reject repeated initialization with `EBUSY`.
    fn init_runtime(&self, args: &LindInitRuntimeArgs) -> LindResult<()>;

    fn belongs_to_runtime(&self, exe_path: &str) -> LindResult<bool>;

    /// Translation alone does not establish that the address is safe to access.
    fn get_host_address(
        &self,
        cage_id: CageId,
        guest_address: GuestAddress,
    ) -> LindResult<HostAddress>;

    fn get_guest_address(
        &self,
        cage_id: CageId,
        host_address: HostAddress,
    ) -> LindResult<GuestAddress>;

    /// An unknown cage must result in ENOENT.
    fn get_cage_abi(&self, cage_id: CageId) -> LindResult<AbiDescriptor>;

    /// Number of bytes to request for the initial cage's reservation.
    fn reservation_size(&self) -> LindResult<u64>;

    /// Width of guest pointers used by the runtime (32 or 64 bits).
    fn guest_address_bits(&self) -> LindResult<u8>;

    /// Overrides the default syscall pointer convention for the guest width.
    fn syscall_pointer_translation(&self) -> Option<SyscallPointerTranslation> {
        None
    }

    /// Prepare an image without creating a thread. For initial cages, Core
    /// reserves memory and initializes its vmmap before this call.
    fn init_cage(
        &self,
        cage_id: CageId,
        exe_path: &str,
        init_args: &LindInitArgs,
        is_staging: bool,
    ) -> LindResult<()>;

    /// Exec-only replacement. Invoke `commit` exactly once after the old
    /// image can no longer resume and before the replacement starts; drop it
    /// without invoking it if replacement fails before that point.
    /// The representation of errors after the point of no return remains
    /// unresolved in the draft.
    fn apply_staging_cage(
        &self,
        staging_id: CageId,
        target_cage_id: CageId,
        commit: ExecCommit,
    ) -> LindResult<()>;

    /// Cross-runtime exec: release the image of `cage_id` so that another
    /// runtime can take over the cage. Called on `thread_id`, the cage's only
    /// thread, from its exec syscall; this is the point of no return.
    ///
    /// The runtime unwinds the calling continuation and, at its scheduling
    /// point (off guest and handler stacks), releases its state for the cage
    /// as `terminate_cage` would, keeping Core's cage record, then calls
    /// `handoff` with the thread's ID instead of `LindCore::thread_exited`.
    /// The thread runs no more guest code; its host thread ends afterwards.
    /// For `ExecHandoffResult::Exited`, the runtime reports the cage exit to
    /// its cage manager. An error means the image was not released and
    /// `handoff` was dropped without being called.
    fn release_exec_image(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        handoff: ExecHandoff,
    ) -> LindResult<()> {
        let _ = (cage_id, thread_id, handoff);
        Err(LindError::Other(Errno::ENOSYS))
    }

    /// Request cage-state duplication without creating a thread. Core has
    /// reserved the child's address space; construction may be deferred until
    /// the scheduling point described in Lind-IF section 5.
    fn duplicate_cage(
        &self,
        cage_id: CageId,
        new_cage_id: CageId,
        vmmap_copier: std::sync::Arc<dyn VmmapCopier>,
    ) -> LindResult<()>;

    /// Tear down cage execution and runtime metadata synchronously.
    fn terminate_cage(&self, cage_id: CageId) -> LindResult<()>;

    /// Register an initial thread without waiting for it to execute or exit.
    /// Staging and logical stop state still gate execution.
    fn create_thread(
        &self,
        cage_id: CageId,
        thread_id: ThreadId,
        args: &LindCloneArgs,
    ) -> LindResult<()>;

    /// Hold guest continuations through handler unwind and attempt requested
    /// TID stores at the prescribed scheduling point; store faults are ignored.
    /// `new_thread_id` is allocated by Core. The source continuation resumes
    /// with `args.parent_result` and the new one with `args.child_result`.
    fn duplicate_thread(
        &self,
        source_cage_id: CageId,
        source_thread_id: ThreadId,
        destination_cage_id: CageId,
        new_thread_id: ThreadId,
        args: &LindThreadDuplicateArgs,
    ) -> LindResult<()>;

    /// Commit `thread_id` to exit with `status`, the thread's exit value (the
    /// host exit code when it is the cage's last thread).
    fn terminate_thread(&self, cage_id: CageId, thread_id: ThreadId, status: i32) -> LindResult<()>;

    /// Core queued a signal for `cage_id`, or a queued signal may have become
    /// deliverable after an unblock, and selected `thread_id` to observe it.
    /// Core notifies on every queue insertion, including blocked signals. The
    /// runtime must consult Core's bookkeeping, and once a signal is
    /// deliverable arrange for that thread to obtain it from Core (e.g.
    /// `lind_get_first_signal`) and deliver it. Blocked signals must not be
    /// delivered. This only notifies; it must not dequeue or deliver
    /// synchronously.
    fn notify_signal(&self, cage_id: CageId, thread_id: ThreadId) -> LindResult<()>;

    /// Invoke a grate handler synchronously in the specified cage.
    fn run_handler(&self, cage_id: CageId, call: &LindHandlerCall) -> LindResult<HandlerReturn>;

    /// A reservation is requested before `init_cage` with address zero,
    /// `PROT_NONE`, `MAP_PRIVATE | MAP_ANONYMOUS`, fd -1, offset zero, and
    /// the size from `reservation_size`. On success the runtime owns it until
    /// `terminate_cage`, including when image loading fails.
    ///
    /// Non-reservation requests may carry Lind's `MAP_RUNTIME` flag when
    /// dispatched by RawPOSIX during cage initialization. The runtime must
    /// consume or strip this internal flag before invoking host mapping APIs.
    /// Core treats the range as opaque: the runtime may change its host
    /// mappings and protections and must duplicate its contents during fork.
    fn do_mmap(
        &self,
        cage_id: CageId,
        args: &LindMmapArgs,
        is_reservation: bool,
    ) -> LindResult<HostAddress>;

    fn do_mprotect(&self, cage_id: CageId, args: &LindMprotectArgs) -> LindResult<()>;

    /// Release host pages. Callers that must retain a cage reservation remap
    /// the range with `PROT_NONE` through `do_mmap` instead.
    fn do_munmap(&self, cage_id: CageId, args: &LindMunmapArgs) -> LindResult<()>;

    /// Duplicate a mapped range without consulting Core's Vmmap. The caller
    /// holds the source Vmmap lock and discards the destination on failure.
    /// Runtime-managed (`MAP_RUNTIME`) entries are not passed to this hook.
    fn do_duplicate_mapping(&self, args: &LindDuplicateMappingArgs) -> LindResult<()>;
}

/// The runtime-to-Core lifecycle services (Lind-IF section 8). Core registers
/// its implementation once at boot with [`register_core`], before any cage
/// runs, so runtimes do not depend on Core's implementation.
pub trait LindCore: Send + Sync {
    /// The runtime retired `thread_id` of `cage_id`: after `TerminateThread`
    /// committed it to exit, or after it faulted, it runs no more guest code
    /// and the call is made off its guest and handler stacks. Core removes the
    /// thread; for the cage's last thread it waits for in-flight grate calls
    /// into the cage, has the runtime release the cage (`TerminateCage`) and
    /// finalizes it (zombie, SIGCHLD). Called exactly once per thread exit.
    /// Returns whether this was the cage's last thread.
    fn thread_exited(&self, cage_id: CageId, thread_id: ThreadId) -> bool;
}

static CORE: OnceLock<&'static dyn LindCore> = OnceLock::new();

/// Registers Core's services. Later registrations are ignored.
pub fn register_core(core: &'static dyn LindCore) {
    let _ = CORE.set(core);
}

/// Core's registered services.
///
/// # Panics
/// If Core has not registered with [`register_core`].
pub fn core() -> &'static dyn LindCore {
    *CORE.get().expect("Lind-IF: Core services are not registered")
}
