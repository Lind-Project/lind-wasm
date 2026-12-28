//! This module provides a global runtime-state lookup mechanism for lind-3i and lind-wasm, enabling
//! controlled transfers of execution across cages, grates, and threads.
//!
//! In lind-wasm, runtime control is not always confined to a single Wasmtime instance or a single
//! linear call stack. There are two primary scenarios in which lind-3i must explicitly locate and
//! re-enter a different runtime state.
//!
//! Importantly, not all re-entries into Wasmtime are equivalent. Some operations require resuming
//! execution in the *same continuation context* (i.e., the same instance and asyncify state),
//! while others only require access to a compatible instance that shares the same linear memory.
//!
//! The mechanisms in this module distinguish between these cases explicitly.
//!
//! ---
//! ## Scenario 1: Process-like operations (`fork`, `exec`, `exit`)
//!
//! The first scenario occurs during process-like operations such as `fork`, `exec`, and `exit`. These
//! operations require Wasmtime to create, clone, or destroy existing Wasm instances. After RawPOSIX
//! completes the semantic handling of a `fork`, `exec`, or `exit` operation, execution must return to
//! Wasmtime to continue running Wasm code. Importantly, the cage that performs the `fork`, `exec`, or
//! `exit` logic is not necessarily the same cage or grate that originally issued the system call. As
//! a result, lind-3i cannot rely on an implicit “current” runtime state. Instead, it must be able to
//! retrieve the Wasmtime execution context.
//!
//! These operations are also continuation-sensitive, which means that the execution must resume in
//! the *same Wasmtime instance* that originally issued the syscall.
//!
//! In particular, `fork` / `exit` rely on Asyncify to suspend and later resume execution via paired
//! `start_unwind` / `stop_unwind` and `start_rewind` / `stop_rewind` operations. These transitions
//! must occur within the same continuation context, which is the same Wasmtime instance and
//! associated asyncify runtime state. Resuming execution in a different instance, even one that
//! shares linear memory, breaks this invariant and can result in missed callbacks or incorrect
//! return values.
//!
//! As a result, lind-3i must be able to retrieve *the active execution context* corresponding
//! to a specific `(cage_id, tid)` when handling these operations.
//!
//! ---
//! ## Scenario 2: Grate calls (cross-module execution transfers)
//!
//! The second scenario arises during grate calls. Grate calls involve cross-module execution transfers,
//! where control jumps from one Wasm module to another (for example, from a cage into a grate, or between
//! grates). Supporting these jumps similarly requires the ability to locate and enter the runtime state
//! of a different module than the one currently executing.
//!
//! Unlike fork, exec, and exit, grate calls are not continuation-sensitive. A grate call does not need
//! to resume execution in the exact Wasmtime instance that originally issued the transfer. Instead, it
//! only needs to enter a compatible execution context for the target grate. In lind-3i, this compatible
//! context is represented not as a single shared runtime state, but as a pool of independent grate workers.
//! Each worker consists of:
//! - its own Wasmtime `Store`,
//! - its own instantiated grate `Instance`, and
//! - its own independent Wasm call stack region.
//!
//! Operationally, a grate call is executed by leasing one worker from the target grate’s worker pool,
//! invoking the grate entry function inside that worker, and returning the worker to the pool when the
//! call finishes. This means that a grate call should be understood as a transfer into an available worker
//! context, rather than as a re-entry into one globally shared grate instance. This worker-based
//! structure is what makes grate-call concurrency possible.
//!
//! A Wasmtime `Store` is an execution boundary: it owns the runtime state associated with a particular
//! instance execution, including stack state and other mutable execution-local state. By giving each
//! worker its own `Store` and `Instance`, lind-3i ensures that concurrent grate calls do not execute
//! inside the same Wasmtime runtime context. As a result, parallel grate calls do not contend on a shared
//! Wasm call stack, do not overwrite each other’s instance-local execution state, and do not require
//! continuation matching of the kind needed by Asyncify-based process operations.
//!
//! This design also explains why grate calls use a different lookup mechanism from continuation-sensitive
//! operations. For fork / exit, lind-3i must recover the specific active execution context associated with
//! a given (cage_id, tid), because execution must resume in the same continuation. For grate calls, by
//! contrast, lind-3i only needs to obtain some available worker for the target grate, because correctness
//! depends on entering a compatible grate instance, not on resuming a previously suspended continuation.
use anyhow::Context;
use std::collections::HashMap;
use std::env;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Mutex, OnceLock};
mod worker_pool;
use sysdefs::constants::fs_const::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use sysdefs::constants::lind_platform_const;
use sysdefs::constants::lind_platform_const::*;
use sysdefs::constants::syscall_const::MMAP_SYSCALL;
use threei::threei::make_syscall;
use wasmtime::error::Context as WasmtimeContext;
use wasmtime::{Engine, Global, Linker, Module, Store, TypedFunc, Val};
use worker_pool::WorkerPool;

type PassFptrTyped = TypedFunc<
    (
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
    ),
    i64,
>;

type WorkerId = u64;

const DEFAULT_GRATE_WORKERS: usize = MAX_GRATE_WORKERS;
const GRATE_WORKERS_ENV: &str = "LIND_GRATE_WORKERS";

/// Concurrency policy for a grate handler.
///
/// This determines whether multiple submitted grate calls may execute
/// concurrently on different workers, or whether entry must be serialized.
pub enum ConcurrencyMode {
    /// Allow multiple calls to execute concurrently as long as distinct
    /// workers are available in the pool.
    Parallel,

    /// A single call request is addressed at a time even though requests
    /// are made concurrently.
    Serialized,
}

/// Template used to instantiate grate workers.
///
/// A `GrateTemplate` contains the shared, immutable ingredients needed to
/// construct worker-local execution contexts for the same grate module.
/// Each worker clones or reuses these components to create its own
/// `Store + Instance` runtime state.
pub struct GrateTemplate<T> {
    /// The Wasmtime engine used to create worker-local stores and instances.
    ///
    /// This is shared across all workers for the same grate.
    pub engine: Engine,

    /// The compiled grate module that each worker instantiates.
    ///
    /// All workers created from the same template execute this same module,
    /// but do so inside independent stores / instances.
    pub module: Module,

    /// The linker used to instantiate the grate module and attach its imports.
    ///
    /// Each worker starts from this template linker and clones it during
    /// worker creation so that instantiation can proceed independently.
    pub linker: Linker<T>,
}

/// Marshalled arguments for one grate call.
///
/// A `GrateRequest` represents one cross-module execution transfer into a
/// grate worker. It includes the callee function pointer together with the
/// calling cage identity and up to six `(value, cageid)` argument pairs.
///
/// The `argNcageid` fields identify the ownership / address-space context
/// associated with pointer-like arguments, allowing the callee side to
/// interpret cross-cage values correctly.
pub struct GrateRequest {
    /// Address of the function ptr argument passed by the caller,
    /// used for indirect dispatch inside the grate.
    pub handler_addr: u64,
    /// Identity of the calling cage, used for invoking the correct handler.
    pub cageid: u64,
    pub arg1: u64,
    pub arg1cageid: u64,
    pub arg2: u64,
    pub arg2cageid: u64,
    pub arg3: u64,
    pub arg3cageid: u64,
    pub arg4: u64,
    pub arg4cageid: u64,
    pub arg5: u64,
    pub arg5cageid: u64,
    pub arg6: u64,
    pub arg6cageid: u64,
}

/// One reusable grate execution worker.
///
/// A `GrateWorker` is the concrete execution unit for grate calls. Each worker
/// owns its own Wasmtime `Store` and `Instance`, but may still be attached to
/// the same underlying linear memory as other workers. To preserve isolation,
/// each worker is assigned a dedicated stack slot inside the shared stack arena.
struct GrateWorker<T: 'static> {
    /// Logical identifier of this worker within the handler’s pool.
    ///
    /// The worker id is also used to derive the worker’s private stack slot.
    worker_id: WorkerId,

    /// Worker-local Wasmtime store.
    ///
    /// This store holds the execution state for this worker and isolates its
    /// runtime context from other concurrently executing workers.
    store: Store<T>,

    /// Typed handle to the grate entry export, if present.
    ///
    /// This is usually the `pass_fptr_to_wt` trampoline used to enter the
    /// grate from the handler. It is cached here to avoid resolving the export
    /// on every call.
    pass_fptr_func: Option<PassFptrTyped>,

    /// Handle to this worker's mutable Wasm stack pointer global.
    ///
    /// This is cached for the same reason as `pass_fptr_func`: every grate call
    /// resets the worker stack, so resolving the export on each call adds fixed
    /// overhead to even trivial grate calls.
    stack_pointer: Global,

    /// Base address of this worker’s assigned stack slot in the stack arena.
    ///
    /// This marks the first usable byte of the worker’s dedicated stack region.
    stack_base: u32,

    /// Top address of this worker’s assigned stack slot.
    ///
    /// Before each call, the worker resets its `__stack_pointer` to this value
    /// so execution starts from a clean stack state within its own slot.
    stack_top: u32,
}

/// Compute the base address of the stack region assigned to a specific worker.
///
/// Each grate worker owns a dedicated stack slot inside the global stack arena.
/// This function maps a logical `worker_id` to the first usable byte of that
/// worker’s stack, skipping over the guard region placed before the slot.
fn worker_stack_base(cageid: u64, workerid: WorkerId) -> u32 {
    let stack_arena_base = lind_platform_const::get_stack_arena_base(cageid as usize)
        .unwrap_or_else(|| {
            panic!("STACK_ARENA_BASE is not initialized for cageid {}", cageid);
        });
    stack_arena_base
        + (workerid as u32 - 1) * (GRATE_STACK_GUARD_SIZE + GRATE_STACK_SLOT_SIZE)
        + GRATE_STACK_GUARD_SIZE
}

/// Compute the top address of the stack region assigned to a specific worker.
///
/// The returned address is used to reset the worker’s `__stack_pointer` before
/// starting a new grate call, ensuring that each invocation begins with a clean
/// stack state inside that worker’s private stack slot.
fn worker_stack_top(cageid: u64, workerid: WorkerId) -> u32 {
    worker_stack_base(cageid, workerid) + GRATE_STACK_SLOT_SIZE
}

fn configured_grate_workers() -> usize {
    // Defaults to MAX_GRATE_WORKERS; set LIND_GRATE_WORKERS to configure a smaller positive pool size.
    env::var(GRATE_WORKERS_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|count| *count > 0)
        .map(|count| count.min(MAX_GRATE_WORKERS))
        .unwrap_or(DEFAULT_GRATE_WORKERS)
}

/// Each worker has a private Store and stack. The pool leases it for
/// the duration of a synchronous call on the submitting thread.
pub struct GrateHandler<T: 'static> {
    grate_id: u64,
    pool: WorkerPool<GrateWorker<T>>,
}

impl<T: 'static> GrateHandler<T> {
    pub fn begin_shutdown(&self) {
        self.pool.begin_shutdown();
    }

    pub fn wait_for_idle(&self) {
        self.pool.wait_for_idle();
    }

    // Keep the 14-word request in the caller through worker checkout.
    #[inline(always)]
    pub fn submit(&self, req: GrateRequest) -> anyhow::Result<i64> {
        self.pool
            .with_worker(|worker| worker.run(req))
            .ok_or_else(|| anyhow::anyhow!("grate handler {} is shutting down", self.grate_id))?
    }
}

impl<T: 'static> GrateWorker<T> {
    /// Reset this worker’s stack pointer to the top of its private stack slot.
    ///
    /// Grate workers are reusable execution contexts. Before each new grate call,
    /// the worker’s Wasm stack pointer is reset so that the next invocation starts
    /// from a clean stack state rather than inheriting frames or stack position
    /// from a previous call.
    fn reset_worker_stack(&mut self) {
        let sp = self.stack_top;
        self.stack_pointer
            .set(&mut self.store, Val::I32(sp as i32))
            .expect("failed to set __stack_pointer");
    }

    /// Run one grate request inside this worker.
    ///
    /// Execution happens inside this worker’s private `Store` and `Instance`,
    /// which isolates its runtime state from other concurrently executing workers.
    /// The worker resets its stack, resolves the exported grate entry function,
    /// and invokes `pass_fptr_to_wt` with the marshalled request arguments.
    #[inline(always)]
    fn run(&mut self, req: GrateRequest) -> anyhow::Result<i64> {
        #[cfg(feature = "debug-grate-calls")]
        {
            println!(
                "Worker {} handling grate request for cage {}, handler_addr: {:#x}",
                self.worker_id, req.cageid, req.handler_addr
            );
        }

        self.reset_worker_stack();

        let func = self.pass_fptr_func.as_ref().ok_or_else(|| {
            anyhow::anyhow!("no pass_fptr_func found in worker {}", self.worker_id)
        })?;

        let ret = func
            .call(
                &mut self.store,
                (
                    req.handler_addr,
                    req.cageid,
                    req.arg1,
                    req.arg1cageid,
                    req.arg2,
                    req.arg2cageid,
                    req.arg3,
                    req.arg3cageid,
                    req.arg4,
                    req.arg4cageid,
                    req.arg5,
                    req.arg5cageid,
                    req.arg6,
                    req.arg6cageid,
                ),
            )
            .map_err(|e| {
                anyhow::anyhow!(
                    "pass_fptr_to_wt trapped in worker {}: {:#}",
                    self.worker_id,
                    e
                )
            })?;

        #[cfg(feature = "debug-grate-calls")]
        println!(
            "Worker {} got result {} from pass_fptr_to_wt",
            self.worker_id, ret
        );
        Ok(ret)
    }
}

/// Create a single grate worker.
///
/// A worker is an independently executable `Store + Instance + call stack`
/// context for one grate module. Workers are the unit of grate-call execution:
/// each submitted request runs inside one worker borrowed from the handler’s
/// pool.
///
/// Although different workers own different Wasmtime `Store`s and `Instance`s,
/// they are attached to the same underlying linear memory region. As a result,
/// workers must not share the same stack range inside linear memory.
///
/// To preserve isolation between concurrent grate calls, lind-wasm partitions
/// the grate stack arena into per-worker stack slots at instantiation time.
/// Each worker is then assigned its own dedicated stack slot, and later resets
/// its `__stack_pointer` to that slot before beginning execution.
///
/// The stack-slot partitioning is established by
/// `instantiate_with_lind_thread()`. See that function’s comments for the
/// detailed layout and attachment semantics.
pub fn create_worker<T>(
    template: &GrateTemplate<T>,
    host: T,
    cageid: u64,
    worker_id: WorkerId,
) -> anyhow::Result<GrateWorker<T>>
where
    T: Clone + 'static,
{
    let mut store = Store::new(&template.engine, host);

    let linker: Linker<T> = template.linker.clone();

    let (instance, _, _) = linker
        .instantiate_with_lind_thread(&mut store, &template.module, false)
        .context("failed to instantiate grate module")?;

    let pass_fptr_func = match instance.get_export(&mut store, "pass_fptr_to_wt") {
        Some(_) => Some(instance.get_typed_func::<(
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
            u64,
        ), i64>(&mut store, "pass_fptr_to_wt")?),
        None => None,
    };

    let stack_base = worker_stack_base(cageid, worker_id);
    let stack_top = worker_stack_top(cageid, worker_id);

    // The slot starts PROT_NONE (see new_started_impl_with_lind); activate
    // just this worker's own slot now. Leave the guard page before it
    // PROT_NONE so stack overflow still traps.
    make_syscall(
        cageid,
        (MMAP_SYSCALL) as u64,
        0,
        cageid,
        stack_base as u64,
        cageid,
        (stack_top - stack_base) as u64,
        cageid,
        (PROT_READ | PROT_WRITE) as u64,
        cageid,
        (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as u64,
        cageid,
        // we need to pass -1 here, but since make_syscall only accepts u64
        // and rust does not directly allow things like -1 as u64, so we end up with this weird thing
        (0 - 1) as u64,
        cageid,
        0,
        cageid,
    );

    let stack_pointer = instance
        .get_global(&mut store, "__stack_pointer")
        .ok_or_else(|| anyhow::anyhow!("missing __stack_pointer"))?;

    Ok(GrateWorker {
        worker_id,
        store,
        pass_fptr_func,
        stack_pointer,
        stack_base,
        stack_top,
    })
}

/// Create and initialize a grate handler for one cage.
///
/// A `GrateHandler` owns the reusable worker pool for the target grate and
/// defines how incoming grate calls are scheduled. In `Parallel` mode, multiple
/// calls may execute concurrently by leasing different workers. In `Serialized`
/// mode, a single worker ensures that only one call runs at a time.
///
/// This function eagerly creates the configured worker pool so that the handler
/// is ready to serve grate calls immediately after registration.
///
/// By default, the pool size is MAX_GRATE_WORKERS; set LIND_GRATE_WORKERS
/// to configure it.
pub fn create_handler_for_cage<T: Clone + 'static>(
    template: &GrateTemplate<T>,
    host: T,
    cageid: u64,
    concurrency_mode: ConcurrencyMode,
) -> anyhow::Result<GrateHandler<T>> {
    let worker_count = match concurrency_mode {
        ConcurrencyMode::Parallel => configured_grate_workers(),
        ConcurrencyMode::Serialized => 1,
    };
    let mut workers = Vec::with_capacity(worker_count);
    for id in 1..=worker_count as u64 {
        let worker = create_worker(template, host.clone(), cageid, id)
            .with_context(|| format!("failed to create worker {id} for cageid {cageid}"))?;
        workers.push(worker);
    }
    Ok(GrateHandler {
        grate_id: cageid,
        pool: WorkerPool::new(workers),
    })
}

#[derive(Clone, Copy)]
pub struct VmCtxWrapper {
    pub vmctx: NonNull<c_void>,
}

unsafe impl Send for VmCtxWrapper {}
unsafe impl Sync for VmCtxWrapper {}

impl VmCtxWrapper {
    // exposes the raw mutable pointer
    #[inline]
    pub fn as_ptr(self) -> *mut c_void {
        self.vmctx.as_ptr()
    }
}

/// Per-cage, per-thread *active* `VMContext` table.
///
/// This table stores the *currently active* Wasmtime execution context for each thread and is
/// used exclusively for **continuation-sensitive operations** that must resume execution in the
/// same Wasmtime instance that originally issued the syscall.
static VMCTX_THREADS: OnceLock<Vec<Mutex<HashMap<u64, VmCtxWrapper>>>> = OnceLock::new();

/// Initialize the global `VMContext` pool.
///
/// This function must be called exactly once during lind-wasm startup, before any `VMContext` is
/// pushed to or retrieved from the pool. It eagerly allocates one empty queue per possible `cage_id`.
pub fn init_vmctx_pool() {
    VMCTX_THREADS.get_or_init(|| {
        (0..lind_platform_const::MAX_CAGEID)
            .map(|_| Mutex::new(HashMap::new()))
            .collect()
    });
}

/// Register a VMContext according to `(cage_id, tid)` in the per-thread active table.
///
/// This is used exclusively for pthread-related syscalls and thread exit.
/// Grate calls and normal execution never consult this table.
pub fn set_vmctx_thread(cage_id: u64, tid: u64, vmctx: VmCtxWrapper) {
    let tables = VMCTX_THREADS.get().expect("VMCTX_THREADS not initialized");
    let t = tables.get(cage_id as usize).expect("invalid cage_id");
    t.lock().unwrap().insert(tid, vmctx);
}

/// Look up the VMContext
///
/// Returns `None` if the thread has exited or was never registered.
pub fn get_vmctx_thread(cage_id: u64, tid: u64) -> Option<VmCtxWrapper> {
    let tables = VMCTX_THREADS.get().expect("VMCTX_THREADS not initialized");
    let t = tables.get(cage_id as usize).expect("invalid cage_id");
    t.lock().unwrap().get(&tid).copied()
}

/// Remove a single thread entry.
///
/// Special case:
/// - if `tid == 0`, remove all VMContext entries under `cage_id`.
pub fn rm_vmctx_thread(cage_id: u64, tid: u64) -> bool {
    let Some(tables) = VMCTX_THREADS.get() else {
        println!("rm_vmctx_thread: VMCTX_THREADS not initialized");
        return false;
    };
    let Some(t) = tables.get(cage_id as usize) else {
        println!("rm_vmctx_thread: invalid cage_id {}", cage_id);
        return false;
    };

    let mut guard = t.lock().unwrap();

    if tid == 0 {
        let had_entries = !guard.is_empty();
        guard.clear();
        had_entries
    } else {
        guard.remove(&tid).is_some()
    }
}
