//! Threei (Three Interposition) module
use cage::memory::{check_addr_read, check_addr_rw};
use cage::with_cage;
use core::panic;
use dashmap::DashMap;
use dashmap::DashSet;
use lazy_static::lazy_static;
use once_cell::sync::Lazy;
use std::sync::RwLock;
use sysdefs::constants::err_const::Errno;
use sysdefs::constants::lind_platform_const;
use sysdefs::constants::{PROT_READ, PROT_WRITE}; // Used in `copy_data_between_cages`
use sysdefs::lind_log;
use typemap::datatype_conversion::sc_convert_uaddr_to_host;

use crate::handler_table::{
    _check_cage_handler_exists, _get_handler, _rm_cage_from_handler, _rm_grate_from_handler,
    copy_handler_table_to_cage_impl, print_handler_table, register_handler_impl,
};
use crate::threei_const;

pub use sysdefs::constants::sys_const::{EXIT_GROUP_SYSCALL, EXIT_SYSCALL};

/// Function pointer type for rawposix syscall functions in SYSCALL_TABLE.
pub type RawCallFunc = extern "C" fn(
    target_cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i32;

/// In the 3i library, a trampoline function is a runtime-provided function pointer used
/// to execute grate calls. Each runtime that integrates with 3i supplies its own trampoline
/// implementation, which defines how control is transferred into that runtime when a grate
/// call is dispatched.
pub type GrateTrampolineFn = extern "C" fn(
    in_grate_fn_ptr_u64: u64,
    grateid: u64,
    arg1: u64,
    arg1cageid: u64,
    arg2: u64,
    arg2cageid: u64,
    arg3: u64,
    arg3cageid: u64,
    arg4: u64,
    arg4cageid: u64,
    arg5: u64,
    arg5cageid: u64,
    arg6: u64,
    arg6cageid: u64,
) -> i64;

#[derive(Clone, Copy, Debug)]
pub struct TrampolineEntry {
    pub trampoline: GrateTrampolineFn,
    pub cleanup_funcptr: u64,
}

/// This table stores trampoline functions associated with runtime identifiers, where a
/// runtime identifier denotes the execution environment of the executable (e.g., Wasmtime).
///
/// Each runtime may also carry an associated cleanup function pointer.
lazy_static! {
    // <runtime_id, TrampolineEntry>
    pub static ref TRAMPOLINE_TABLE: DashMap<u64, TrampolineEntry> = DashMap::new();
}

/// `register_trampoline` registers a trampoline function for the given runtime ID.
pub fn register_trampoline(runtime: u64, f: GrateTrampolineFn, cleanup_funcptr: u64) {
    TRAMPOLINE_TABLE.insert(
        runtime,
        TrampolineEntry {
            trampoline: f,
            cleanup_funcptr,
        },
    );
}

/// `get_runtime_trampoline` retrieves the trampoline function associated with the given runtime ID.
/// It returns a copy of the function pointer if present, or None if the runtime has not registered
/// a trampoline.
///
/// This function is used when performing a grate call in `_call_grate_func`.
pub fn get_runtime_trampoline(runtime: u64) -> Option<GrateTrampolineFn> {
    TRAMPOLINE_TABLE.get(&runtime).map(|f| f.trampoline)
}

pub fn get_runtime_cleanup_funcptr(runtime: u64) -> Option<u64> {
    TRAMPOLINE_TABLE
        .get(&runtime)
        .map(|entry| entry.cleanup_funcptr)
}

/// This table maintains a mapping from cage IDs to runtime IDs.
///
/// In the 3i execution model, each cage is associated with exactly one runtime that is responsible
/// for executing grate calls on behalf of that cage. This table records that association so that 3i
/// can determine which runtime trampoline should be used when dispatching a grate call.
///
/// `GRATE_RUNTIME_TABLE` is a global table indexed by `cageid`.
/// Each entry stores an optional runtime ID. A value of `None` indicates that no runtime has been
/// associated with the cage yet.
/// The table is protected by an `RwLock` to allow concurrent reads during grate call dispatch while
/// still permitting exclusive updates when cages are created or torn down.
lazy_static! {
    // The table is pre-allocated to `MAX_CAGEID` entries, all initialized to `None`.
    // <cageid, runtimeid>
    pub static ref GRATE_RUNTIME_TABLE: RwLock<Vec<Option<u64>>> =
        RwLock::new(vec![None; lind_platform_const::MAX_CAGEID as usize]);
}

/// `set_cage_runtime` associates a cage with a runtime ID.
///
/// This function is called from the [wasmtime/lind-3i] when a cage is created or initialized. At that
/// point, the runtime responsible for executing grate calls for the cage is known and recorded here.
///
/// If a runtime is already set:
/// - same value => no-op
/// - different value => panic (logic bug / double-init mismatch)
pub fn set_cage_runtime(cageid: u64, runtime: u64) {
    let idx = cageid as usize;
    let mut table = GRATE_RUNTIME_TABLE.write().unwrap();

    match table[idx] {
        None => table[idx] = Some(runtime),
        Some(existing) if existing == runtime => {}
        Some(existing) => panic!(
            "set_cage_runtime mismatch for cageid {}: existing runtime {} != new runtime {}",
            cageid, existing, runtime
        ),
    }
}

/// `get_cage_runtime` returns the runtime ID associated with the given cage.
///
/// This function is called during grate call dispatch, specifically from `_call_grate_func`, to determine
/// which runtime trampoline should be used to execute the target grate call.
/// If the cage has no associated runtime or the cage ID is out of bounds, this function returns None.
pub fn get_cage_runtime(cageid: u64) -> Option<u64> {
    let idx = cageid as usize;
    let table = GRATE_RUNTIME_TABLE.read().unwrap();

    // Check bounds
    if table.is_empty() || idx >= table.len() {
        return None;
    }

    // Return the runtime ID if present
    table[idx]
}

/// `remove_cage_runtime` removes and returns the runtime ID associated with a cage.
///
/// This function is typically used when a cage is being torn down or its runtime association
/// is no longer valid.
pub fn remove_cage_runtime(cageid: u64) -> Option<u64> {
    let idx = cageid as usize;
    let mut table = GRATE_RUNTIME_TABLE.write().unwrap();

    if table.is_empty() || idx >= table.len() {
        return None;
    }

    let old = table[idx];
    table[idx] = None;
    old
}

/// This function is the core grate-call dispatch entry point in the 3i library.
///
/// · does not execute grate code itself. Instead, it performs runtime resolution and delegates
/// the actual execution of the grate function to the runtime associated with the target grate.
///
/// Given a `grateid`, this function first determines which runtime is responsible for executing
/// grate calls for that grate by consulting the cage-to-runtime mapping. If no runtime is found,
/// this is treated as a fatal configuration error. Once the runtime ID is known, the function
/// retrieves the corresponding trampoline function registered by that runtime. The trampoline
/// is a runtime-provided function pointer that defines how to enter the runtime’s execution context
/// and invoke the requested grate function.
///
/// The trampoline is then invoked with:
/// - the raw function pointer of the target grate function, and
/// - the grate ID and up to six arguments, each paired with the cage ID from which that argument originates.
///
/// This design allows 3i to remain runtime-agnostic: 3i handles routing and metadata, while the
/// runtime is responsible for:
/// (1) entering the correct execution context,
/// (2) performing any required context switches,
/// (3) executing the grate function,
/// and returning the result.
///
/// In the current implementation, the runtime-side execution logic is provided by Wasmtime. The
/// trampoline registered for the Wasmtime runtime is `grate_callback_trampoline` in [wasmtime/run.rs].
fn _call_grate_func(
    grateid: u64,
    in_grate_fn_ptr_u64: u64,
    arg1: u64,
    arg1_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> Option<i64> {
    let runtimeid = match get_cage_runtime(grateid) {
        Some(r) => r,
        None => panic!(
            "[3i|_call_grate_func] grate runtime not found! grateid: {}",
            grateid
        ),
    };

    let trampoline = match get_runtime_trampoline(runtimeid) {
        Some(f) => f,
        None => panic!(
            "[3i|_call_grate_func] grate trampoline not found! runtimeid: {}",
            runtimeid
        ),
    };

    let rc = (trampoline)(
        in_grate_fn_ptr_u64,
        grateid,
        arg1,
        arg1_cageid,
        arg2,
        arg2_cageid,
        arg3,
        arg3_cageid,
        arg4,
        arg4_cageid,
        arg5,
        arg5_cageid,
        arg6,
        arg6_cageid,
    );

    Some(rc)
}

/// EXITING_TABLE:
///
/// A grate/cage does not need to know the upper-level grate/cage information, but only needs
/// to manage where the call goes. I use a global variable table to represent the cage/grate
/// that is exiting. This table will be removed after the corresponding grate/cage performs
/// `exit_syscall`. During the execution of the corresponding operation, all other 3i calls
/// that want to operate the corresponding syscall will be blocked (additional check).
///
/// Only initialize once, and using dashset to support higher performance in high concurrency needs.
pub static EXITING_TABLE: Lazy<DashSet<u64>> = Lazy::new(|| DashSet::new());

/// This function registers an interposition rule, mapping a syscall number from a source cage to
/// a handler function in a destination grate or cage. Used for creating per-syscall routing rules
/// that enable one cage to interpose or handle syscalls on behalf of another.
///
/// For example:
/// I want cage 7 to have system call 34 call into my cage's function foo
///
/// Example:
/// register_handler(
///     foo_addr, 7,  34, SOME_ENTRY_PTR,
///    1, mycagenum,
///    ...)
///
///
/// If a conflicting mapping exists, the function panics to prevent accidental overwrite.
///
/// If a handler is already registered for this (syscall number, in grate function address) pair with the same
/// destination cage, the call is treated as a no-op.
///
/// ## Arguments:
/// - in_grate_fn_ptr_u64: Pointer to the function inside the grate that will handle this syscall.
/// - targetcage: The ID of the cage whose syscall table is being modified (i.e., the source of the syscall).
/// - targetcallnum: The syscall number to interpose on (can be treated as a match-all in some configurations).
/// - handlefunccage: The cage (typically a grate) that owns the destination function to be called.
///
/// ## Returns:
/// 0 on success.
/// ELINDESRCH if either the source (targetcage) or destination (handlefunccage) is in the EXITING state.
/// Panics if there is an attempt to overwrite an existing handler with a different destination cage.
pub fn register_handler(
    _self_cageid: u64, // place holder to fit make_syscall's argument pattern, currently not used in the function
    _target_cageid: u64, // place holder to fit make_syscall's argument pattern, currently not used in the function
    targetcage: u64,
    targetcallnum: u64,  // Syscall number or match-all indicator. todo: Match-all.
    _runtime_id: u64,    // Currently unused, reserved for future potential use
    handlefunccage: u64, // Grate cage id _or_ Deregister flag (`THREEI_DEREGISTER`) or additional information
    in_grate_fn_ptr_u64: u64,
    _arg3cageid: u64,
    _arg4: u64,
    _arg4cageid: u64,
    _arg5: u64,
    _arg5cageid: u64,
    _arg6: u64,
    _arg6cageid: u64,
) -> i32 {
    // Make sure that both the cage that registers the handler and the cage being registered are valid (not in exited state)
    if EXITING_TABLE.contains(&targetcage) || EXITING_TABLE.contains(&handlefunccage) {
        return threei_const::ELINDESRCH as i32;
    }

    // Actual implementation is in handler_table module according to feature flag
    register_handler_impl(
        targetcage,
        targetcallnum,
        handlefunccage,
        in_grate_fn_ptr_u64,
    )
}

/// This copies the handler table used by a cage to another cage.
/// This is often useful for calls like fork, so that a grate can later
/// add or remove entries.
///
/// Note that this call is itself made through a syscall and is thus
/// interposable.
///
/// ## Arguments:
/// - srccage: The ID of the cage whose handler mappings are being copied.
/// - targetcage: The ID of the cage receiving the copied handler mappings.
///
/// ## Returns:
/// - 0 on success.
/// - `ELINDESRCH` if either source or target cage is in the EXITING state.
/// - `ELINDAPIABORTED` if srccage has no existing handler table.
pub fn copy_handler_table_to_cage(
    _thiscage: u64,
    _targetcage: u64,
    srccage: u64,
    targetcage: u64,
    _arg2: u64,
    _arg2cage: u64,
    _arg3: u64,
    _arg3cage: u64,
    _arg4: u64,
    _arg4cage: u64,
    _arg5: u64,
    _arg5cage: u64,
    _arg6: u64,
    _arg6cage: u64,
) -> u64 {
    // Verifies that neither srccage nor targetcage are in the EXITING state to avoid
    // copying from or to a cage that may be invalid.
    if EXITING_TABLE.contains(&targetcage) || EXITING_TABLE.contains(&srccage) {
        return threei_const::ELINDESRCH as u64;
    }

    // Actual implementation is in handler_table module according to feature flag
    copy_handler_table_to_cage_impl(srccage, targetcage)
}

/// actually performs a call.  Not interposable
///
/// This actually performs a threei call.  It is not interposable.  This
/// is the most commonly used and simplest API, despite the number of
/// arguments.  All the code here does is route the call to the corresponding
/// handler and deal with error situations.
///
/// Note that this call is itself not interposable, since this is the base
/// call used to route other calls and do the interposition.  In theory, this
/// could be changed, but it doesn't seem useful to do so.
///
/// This is the main entry point used by cages or grates to invoke system calls through the
/// 3i layer. The function inspects the caller’s interposition configuration (if any) and
/// either routes the syscall to a grate for handling or directly invokes the corresponding
/// function in the RawPOSIX layer.
///
/// ## Behavior:
/// If the target_cageid is in the process of exiting and the syscall is not `EXIT_SYSCALL`,
/// the call is aborted early with `ELINDESRCH`
///
/// If the calling self_cageid has any handlers registered, the call is redirected to the
/// corresponding grate closure
///
/// If the syscall is EXIT_SYSCALL, performs global cleanup
///
/// If direct RawPOSIX call, falls back to invoking the syscall from SYSCALL_TABLE directly by number.
///
/// ## Arguments:
/// - self_cageid: The ID of the cage issuing the syscall (used to look up interposition rules
/// and access memory).
/// - syscall_num: Numeric syscall identifier, used to determine routing and rawposix function.
/// - syscall_name: A pointer (in Wasm memory) to the UTF-8 encoded string representing the
/// syscall name. Only relevant for grate calls.
/// - target_cageid: The target of the syscall (typically same as self_cageid, but may differ
/// in inter-cage calls).
/// - arg1..arg6: The six argument values passed to the syscall.
/// - arg1_cageid..arg6_cageid: The cage IDs that own the memory or context associated with
/// each argument.
///
/// Returns:
/// - `i32` syscall result.
/// - Returns `ELINDESRCH` if the target cage is in `EXITING_TABLE` and the syscall is not an exit.
/// - Returns `ELINDAPIABORTED` if the syscall number does not exist in the known syscall table.
/// - Returns the result of the interposed or rawposix syscall if executed successfully.
/// - Panics if the syscall was routed to a grate, but the corresponding exported function could
/// not be resolved.
pub fn make_syscall(
    self_cageid: u64, // is required to get the cage instance
    syscall_num: u64,
    _syscall_name: u64, // syscall name pointer in the calling Wasm instance
    target_cageid: u64,
    arg1: u64,
    arg1_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i32 {
    // Block cross-cage calls to a dead or removed cage (e.g. grate-forwarded
    // syscalls).  The cage's own threads are allowed to keep making
    // syscalls until the epoch kill fires — without the self != target
    // guard, the cage's own mmap/futex calls would get -ESRCH and glibc
    // would misinterpret the error as a valid address.
    // EXITING_TABLE persists after remove_cage, catching calls to fully
    // removed cages that is_cage_dead misses (it returns false for None).
    if (cage::is_cage_dead(target_cageid) || EXITING_TABLE.contains(&target_cageid))
        && syscall_num != EXIT_SYSCALL
        && syscall_num != EXIT_GROUP_SYSCALL
        && self_cageid != target_cageid
    {
        return -(Errno::ESRCH as i32);
    }

    // TODO:
    // if there's a better to handle
    // now if only one syscall in cage has been registered, then every call of that cage will check (extra overhead)
    if let Some((grateid, in_grate_fn_ptr_u64)) =
        _get_handler(self_cageid, syscall_num, target_cageid)
    {
        // RawPOSIX special case: directly call the function pointer
        if grateid == lind_platform_const::RAWPOSIX_CAGEID
            || grateid == lind_platform_const::WASMTIME_CAGEID
        {
            // Second check: catch in-flight grate-forwarded calls that
            // passed the initial check before is_dead was set or the cage
            // was removed.
            if (cage::is_cage_dead(target_cageid) || EXITING_TABLE.contains(&target_cageid))
                && syscall_num != EXIT_SYSCALL
                && syscall_num != EXIT_GROUP_SYSCALL
                && self_cageid != target_cageid
            {
                return -(Errno::ESRCH as i32);
            }
            let func: RawCallFunc =
                unsafe { std::mem::transmute::<u64, RawCallFunc>(in_grate_fn_ptr_u64) };
            return func(
                target_cageid,
                arg1,
                arg1_cageid,
                arg2,
                arg2_cageid,
                arg3,
                arg3_cageid,
                arg4,
                arg4_cageid,
                arg5,
                arg5_cageid,
                arg6,
                arg6_cageid,
            );
        }
        // Threei special case: if the call is an interposed 3i call
        if grateid == lind_platform_const::THREEI_CAGEID {
            // threei special case: directly call the function pointer
            let func: GrateTrampolineFn =
                unsafe { std::mem::transmute::<u64, GrateTrampolineFn>(in_grate_fn_ptr_u64) };
            // make_syscall's own contract stays i32 — see the ret-as-i32 note below.
            return func(
                self_cageid,
                target_cageid,
                arg1,
                arg1_cageid,
                arg2,
                arg2_cageid,
                arg3,
                arg3_cageid,
                arg4,
                arg4_cageid,
                arg5,
                arg5_cageid,
                arg6,
                arg6_cageid,
            ) as i32;
        }

        // Grate case: call into the corresponding grate function
        // <targetcage, targetcallnum, in_grate_fn_ptr_u64, this_grate_id>
        // Theoretically, the complexity is O(1), shouldn't affect performance a lot

        // Track this in-flight grate dispatch so cage_finalize() waits
        // for it to complete before removing the cage.
        //
        // If the cage is already dead, return early.
        let cage_dead = with_cage(grateid, |grate| {
            grate
                .grate_inflight
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if grate.is_dead.load(std::sync::atomic::Ordering::Acquire) {
                grate
                    .grate_inflight
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                return -(Errno::ESRCH as i32);
            }
            0
        });

        if cage_dead != Some(0) {
            return -(Errno::ESRCH as i32);
        }

        let grate_result = _call_grate_func(
            grateid,
            in_grate_fn_ptr_u64,
            arg1,
            arg1_cageid,
            arg2,
            arg2_cageid,
            arg3,
            arg3_cageid,
            arg4,
            arg4_cageid,
            arg5,
            arg5_cageid,
            arg6,
            arg6_cageid,
        );

        // Decrement the in-flight counter now that the dispatch returned.
        with_cage(grateid, |grate| {
            grate
                .grate_inflight
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        });

        if let Some(ret) = grate_result {
            // make_syscall's own contract stays i32 (regular syscall results).
            // _call_grate_func is now i64 to support dispatch_lib_call's wider
            // library-call return values (double/int64_t/pointer scalars) — this
            // register_handler-based syscall path doesn't need the extra width.
            return ret as i32;
        } else {
            // syscall has been registered to register_handler but grate's entry function
            // doesn't provide
            // Panic here because this indicates error happens in wasmtime side when attaching
            // the module closure, which is a system-level error
            panic!(
                "[3i|make_syscall] grate call not found! grateid: {}",
                grateid
            );
        }
    }

    // _get_handler returned None — the target_map for this
    // (self_cageid, syscall_num) exists but has no dest_grateid entry.
    panic!(
        "[3i|make_syscall] _get_handler returned None for self_cageid={} syscall_num={}",
        self_cageid, syscall_num
    );
}

/***************************** trigger_harsh_cage_exit & harsh_cage_exit *****************************/
///
/// used to indicate a cage will terminate immediately.  Non-interposable
///
/// This is triggered by the caging or signaling infrastructure to indicate
/// that a cage will (uncleanly) exit.   This will trigger a harsh_cage_exit
/// call which will go through the respective grates until reaching threei's
/// version of the call.  This call can be thought of as notifying the grates
/// and microvisor of the harsh exit of the program.
///
/// This call is done first for two reasons.  First, this helps threei more
/// quickly block other calls which would go to that cage (if is a grate or
/// similar).   Second, if a grate does not pass the harsh_cage_exit call down,
/// it would not be cleaned up by threei.  This call gives threei a chance
/// to know that the cage is exiting and perform some cleanup.
///
/// This call is non-interposable, unlike harsh_cage_exit, which it calls.
/// This is because this call is not a system call and cannot be triggered
/// by userspace (except performing some sort of action which causes the
/// system to be exited uncleanly by the caging software or similar).
///
/// ## Arguments:
/// - targetcage: The ID of the cage to be exited.
/// - exittype: Numeric reason code indicating why the cage is being forcibly exited (e.g., fault, violation, manual shutdown).
///
/// ## Returns:
/// None
pub fn trigger_harsh_cage_exit(targetcage: u64, exittype: u64) {
    // Mark this cage as exiting (block all future calls to it)
    EXITING_TABLE.insert(targetcage);

    // Eagerly remove references to this cage from handler table
    _rm_grate_from_handler(targetcage);

    // Attempt to call harsh_cage_exit on all grates that might interpose on it
    // Call harsh_cage_exit so that the interposable handler is triggered
    // This informs all relevant grates down the chain
    let _ = harsh_cage_exit(
        0, targetcage, // target to remove
        exittype,   // reason code
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    );
}

/// used to exit a cage due to memory fault or similar error.  Interposable
///
/// This enables threei to clean up information about a cage (or grate) which
/// has exited.  Namely, pending calls into that cage can have an error value
/// returned and new calls to that cage will result in an error.  A grate
/// receiving such a call must not assume that the calling cage exists anymore
/// in any table except a threei harsh_cage_exit call to a grate beneath it.
///
/// Note that this call may be interposed on but the memory of the cage which
/// is exiting *must not be referenced* (unlike with the normal exit syscall).
/// This is because this call may come from a cage protection fault or similar.
/// The cage which is apparently calling this, may not exist at the point the
/// call is received.
///
/// The microkernel / cage infrastructure uses this call itself when a cage
/// exits due to a fault.  A grate may make this call, but should prefer
/// exit, which allows other grates to cleanup while the cage state is intact.
///
/// ## Arguments:
/// - targetcage: The cage to be exited and cleaned up.
/// - exittype: The reason for the exit.
///
/// ## Returns:
/// - 0 on success.
///
/// TODO: could be extended to return error codes if cleanup or dispatch fails.
pub fn harsh_cage_exit(
    _callnum: u64,
    targetcage: u64,
    exittype: u64,
    _arg1cage: u64,
    _arg2: u64,
    _arg2cage: u64,
    _arg3: u64,
    _arg3cage: u64,
    _arg4: u64,
    _arg4cage: u64,
    _arg5: u64,
    _arg5cage: u64,
    _arg6: u64,
    _arg6cage: u64,
) -> u64 {
    // Call underlying exit syscall to perform cleanup
    // This is a direct underlying RawPOSIX call, so the `name` field will not be used.
    // We pass `0` here as a placeholder in the 3rd argument to avoid any unnecessary performance overhead.
    make_syscall(
        targetcage,
        EXIT_SYSCALL,
        0,
        targetcage,
        exittype,
        targetcage,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    );

    // Actual implementation is in handler_table module according to feature flag
    _rm_cage_from_handler(targetcage);

    _rm_grate_from_handler(targetcage);

    // Remove from EXITING_TABLE if present (cleanup complete)
    EXITING_TABLE.remove(&targetcage);

    0 // success
}

/// Translate `addr` to a host address for `cageid` if it looks like a raw WASM virtual
/// address (< 4 GiB). Addresses already >= 4 GiB are treated as already-translated host
/// addresses (as produced by TRANSLATE_UADDR_TO_HOST in the C glibc wrapper for same-cage
/// pointers). Returns 0 on failure (cage not found or base not set).
#[inline]
fn _ensure_host_addr(cageid: u64, addr: u64) -> u64 {
    if addr < (1u64 << 32) {
        // WASM virtual address — translate using this cage's linear memory base
        let base = cage::get_cage(cageid)
            .and_then(|c| c.vmmap.read().base_address)
            .unwrap_or(0) as u64;
        if base == 0 {
            eprintln!("[3i|copy] no memory base for cage {}", cageid);
            return 0;
        }
        addr + base
    } else {
        // Already a host address
        addr
    }
}

/***************************** copy_data_between_cages *****************************/
///
/// CopyType represents the type of copy operation supported by copy_data_between_cages.
/// RawMemcpy: perform a raw memory copy of exactly `len` bytes.
/// Strncpy:   perform a string copy that stops at the first null byte or `len` limit.
#[repr(u64)]
enum CopyType {
    RawMemcpy = 0,
    Strncpy = 1,
}

/// Conversion implementation to map a numeric `u64` value into a `CopyType` enum.
/// Returns `Ok(CopyType)` for known values (0 = `RawMemcpy`, 1 = `Strncpy`).
/// Returns `Err(())` if the value does not match any supported variant.
impl TryFrom<u64> for CopyType {
    type Error = u64;
    fn try_from(v: u64) -> Result<Self, u64> {
        match v {
            0 => Ok(CopyType::RawMemcpy),
            1 => Ok(CopyType::Strncpy),
            _ => Err(v),
        }
    }
}

/// Helper function to validate that the requested length does not exceed a maximum.
/// Returns Ok(()) if the length is within bounds.
/// Returns Err(error_code) if the length is greater than the allowed maximum.
#[inline]
fn _validate_len(len: u64, max: u64) -> Result<(), u64> {
    if len > max {
        return Err(threei_const::ELINDAPIABORTED);
    }
    Ok(())
}

/// Helper function to validate that a given memory range is valid in a cage.
/// Uses the new vmmap helper functions to check range accessibility.
/// Returns Ok(()) if the range is valid and accessible.
/// Logs an error and returns Err(error_code) if the range is invalid.
#[inline]
fn _validate_range_read(cage: u64, addr: u64, len: usize, what: &str) -> Result<(), u64> {
    match check_addr_read(cage, addr, len) {
        Ok(_) => Ok(()),
        Err(_) => {
            lind_log!(
                THREEI,
                "[3i|copy] range invalid: addr={:#x}, len={}, what={:?}",
                addr,
                len,
                what
            );
            Err(threei_const::ELINDAPIABORTED)
        }
    }
}

/// Helper function to validate that a given memory range has read/write access in a cage.
/// Uses the new vmmap helper functions to check range accessibility.
/// Returns Ok(()) if the range is valid and accessible with read/write permissions.
/// Logs an error and returns Err(error_code) if the range is invalid.
#[inline]
fn _validate_range_rw(cage: u64, addr: u64, len: usize, what: &str) -> Result<(), u64> {
    match check_addr_rw(cage, addr, len) {
        Ok(_) => Ok(()),
        Err(_) => {
            lind_log!(
                THREEI,
                "[3i|copy] range invalid: addr={:#x}, len={}, what={:?}",
                addr,
                len,
                what
            );
            Err(threei_const::ELINDAPIABORTED)
        }
    }
}

/// A helper function that scans length for a null terminator in memory, mimicking
/// strlen behavior in C.
///
/// Given a raw pointer (src) to a memory region, this function checks for the first
/// null byte (0) within a specified `max_len`. This is used for safe copying of
/// C-style strings across cage boundaries.
///
/// ## Arguments:
/// - src: A raw pointer to the beginning of the string in the source cage's memory.
/// - max_len: The maximum number of bytes to scan, acting as a bound to prevent
/// overflow.
///
/// ## Returns:
/// - Some(length) if a null terminator is found within max_len.
/// - None if no null byte is found, indicating a malformed or unterminated string.
fn _strlen_in_cage(cageid: u64, srcaddr: u64, max_len: usize) -> Option<usize> {
    let host_addr = _ensure_host_addr(cageid, srcaddr);
    if host_addr == 0 {
        return None;
    }
    for i in 0..max_len {
        let addr = host_addr.checked_add(i as u64)?;

        // validate this byte before dereference (check_addr_read expects host addresses)
        if check_addr_read(cageid, addr, 1).is_err() {
            return None;
        }

        let byte = unsafe { *(addr as *const u8) };

        if byte == 0 {
            return Some(i);
        }
    }

    None // null terminator not found within max_len
}

/// copies memory across cages.  Interposable
///
/// This copies memory across cages.  One common use of this is to read
/// arguments which are passed by reference instead of by value.  The
/// source and destination cages may each be different from the calling
/// cage.  This may be useful for some grates.
///
/// Note that this call is itself interposable.  While threei does do some
/// checking, in theory, a grate may want to filter or disable this for
/// some descendant cages.
///
/// The maxsize and copytype arguments make the behavor act like strncpy or
/// memcpy.
///
/// ### Multithreading
/// This function performs *range and permission checks* and then copies bytes.
/// It does **not** acquire or hold any locks on the source or destination
/// mappings. In a multithreaded program, other threads (or cages) may
/// concurrently mutate or unmap these regions while the checks or the copy
/// are in progress. The behavior in that case is undefined from the caller’s
/// perspective (typical outcomes include torn reads/writes or faults).
///
/// ### Thread safety
/// This API is **not thread-safe w.r.t. the memory contents**. It is analogous
/// to calling `memcpy`/`strncpy` on raw pointers in C: the caller must ensure
/// that the specified intervals are exclusively owned or otherwise protected
/// for the entire duration of the call.
///
/// **Users need to ensure** that the specified memory regions remain valid,
/// mapped, and stable (i.e., not unmapped, re-mapped, or concurrently written)
/// for the entire duration of this operation.
///
/// ### Scope & constraints
/// - Cross-cage only: `srccage` and `destcage` must be different. Calls with
///   the same cage for source and destination are rejected with `ELINDAPIABORTED`.
/// - No shared memory is assumed between cages; overlapping regions across cages
///   are therefore impossible since wasm linear memory module.
/// - For intra-cage copies, callers should use a local memcpy/memmove path
///   instead of this 3i API.
///
/// ## Arguments:
/// - thiscage: ID of the cage initiating the call (used for address resolution).
/// - srcaddr: Virtual address in srccage where the data starts.
/// - srccage: Cage that owns the source data.
/// - destaddr: Destination virtual address in destcage; if 0, memory will be allocated
/// in this call.
/// - destcage: Cage that will receive the copied data.
/// - len: Number of bytes to copy for memcpy mode or maximum limit for strncpy.
/// - copytype: Type of copy: 0 = raw (memcpy), 1 = bounded string (strncpy).
///
/// ## Returns:
/// - `destaddr` (the destination address where data was written) on success.
/// - `ELINDAPIABORTED` on failure, due to:
///     - Invalid memory ranges or permission checks,
///     - Failed string validation (e.g., missing null terminator).
///     - Invalid copytype.
pub fn copy_data_between_cages(
    _thiscage: u64,
    _targetcage: u64,
    srcaddr: u64,
    srccage: u64,
    destaddr: u64,
    destcage: u64,
    len: u64,
    _arg3cage: u64,
    copytype: u64, // 0=memcpy, 1=strncpy (bounded)
    _arg4cage: u64,
    _arg5: u64,
    _arg5cage: u64,
    _arg6: u64,
    _arg6cage: u64,
) -> u64 {
    // Disallow same-cage copies. This API is for cross-cage transfer only.
    if srccage == destcage {
        lind_log!(
            THREEI,
            "[3i|copy] src and dest cage cannot be the same: {}",
            srccage
        );
        return threei_const::ELINDAPIABORTED;
    }

    // Reject requests where `len` exceeds the maximum allowed linear memory size
    // (`MAX_LIND_SIZE`), since such a copy would exceed the Wasm 32-bit address space.
    if let Err(code) = _validate_len(len, lind_platform_const::MAX_LINEAR_MEMORY_SIZE) {
        lind_log!(THREEI, "[3i|copy] length too large or zero: {}", len);
        return code;
    }
    // destaddr must be provided (no dynamic allocation support)
    if destaddr == 0 {
        panic!("Dynamic allocation not yet supported in copy_data_between_cages");
    }

    // Decide the actual number of bytes to copy depending on CopyType.
    //
    // `RawMemcpy`:
    //   Copies exactly `len` bytes from src to dest.
    //   Use this when the caller already knows the exact byte length of the
    //   source object, for example fixed-size structs, serialized buffers with
    //   known size, or other non-string binary data.
    //
    // `Strncpy`:
    //   Copies a NULL-terminated string from src to dest, bounded by `len`.
    //   Use this only when the caller does not know the string length in advance,
    //   but the source data is guaranteed to be a valid C string, i.e. it must
    //   contain a `'\0'` terminator within the `len` byte limit.
    //
    //   `Strncpy` is not a general "unknown-length buffer" copy. If the source
    //   length is unknown and the data is not NULL-terminated, then 3i has no safe
    //   or well-defined way to determine where the object ends. In that case, the
    //   caller must provide an explicit byte length and use `RawMemcpy`, or the
    //   data format must carry its own length metadata, such as a length-prefixed
    //   buffer.
    let copy_len: usize = match CopyType::try_from(copytype) {
        // memcpy: just copy exactly len bytes
        Ok(CopyType::RawMemcpy) => len as usize,
        // strncpy: copy until '\0'
        Ok(CopyType::Strncpy) => {
            if srcaddr == 0 {
                lind_log!(THREEI, "[3i|copy] src null");
                return threei_const::ELINDAPIABORTED;
            }

            // To safely determine the length of the string to copy, we need to scan for the null terminator.
            let actual_len = match _strlen_in_cage(srccage, srcaddr, len as usize) {
                Some(n) => n + 1, // include '\0'
                None => {
                    lind_log!(THREEI,
                        "[3i|copy] null terminator not found within max length: cage={}, addr={:x}, max_len={}",
                        srccage, srcaddr, len
                    );
                    return threei_const::ELINDAPIABORTED;
                }
            };

            actual_len
        }
        // Reject invalid copytype values
        Err(other) => {
            lind_log!(THREEI, "[3i|copy] invalid copy type: {}", other);
            return threei_const::ELINDAPIABORTED;
        }
    };

    // The C-side glibc wrapper (lind_syscall.c) applies TRANSLATE_UADDR_TO_HOST, which
    // only translates an address when its cageid matches the calling cage (__lind_cageid).
    // Cross-cage addresses (e.g. a pointer owned by a different cage) pass through
    // untranslated as raw WASM virtual addresses. We complete the translation here:
    // addresses below 4GiB are WASM virtual and need the cage's memory base added;
    // addresses >= 4GiB are already host addresses (already translated by C wrapper).
    let host_src_addr = _ensure_host_addr(srccage, srcaddr);
    let host_dest_addr = _ensure_host_addr(destcage, destaddr);

    if host_src_addr == 0 || host_dest_addr == 0 {
        eprintln!(
            "[3i|copy] address translation failed: src={:#x} dest={:#x}",
            srcaddr, destaddr
        );
        return threei_const::ELINDAPIABORTED;
    }

    // Validate that src and dest ranges are accessible (check_addr_read expects host addrs)
    if let Err(code) = _validate_range_read(srccage, host_src_addr, copy_len, "source") {
        return code;
    }
    if let Err(code) = _validate_range_rw(destcage, host_dest_addr, copy_len, "destination") {
        return code;
    }

    // Check for arithmetic overflow before doing pointer arithmetic
    if host_src_addr.checked_add(copy_len as u64).is_none()
        || host_dest_addr.checked_add(copy_len as u64).is_none()
    {
        lind_log!(
            THREEI,
            "[3i|copy] address overflow: src={:#x} len={} dest={:#x}",
            host_src_addr,
            copy_len,
            host_dest_addr
        );
        return threei_const::ELINDAPIABORTED;
    }

    // Actually perform the copy
    unsafe {
        std::ptr::copy_nonoverlapping(
            host_src_addr as *const u8,
            host_dest_addr as *mut u8,
            copy_len,
        );
    }

    // Return destination address as success indicator
    destaddr
}

/***************************** reserve_destination_buffer *****************************/

/// Reserves `bytes` (aligned to `alignment`) of readable/writable,
/// non-executable storage inside `target_cage`'s own destination arena,
/// for a stub running elsewhere that needs to copy pointer-bearing data
/// into `target_cage` before invoking a function there with pointers
/// valid in it. See `cage::reserve_destination`'s own doc for the
/// underlying primitive and its exact failure conditions.
///
/// Arguments (following the make_syscall convention):
///   arg1 = target_cage — the cage whose destination arena receives the
///          reservation
///   arg2 = bytes       — size of the block to reserve
///   arg3 = alignment   — required alignment: a power of two, at most the
///          host page size
///
/// Returns the reserved wasm32 address inside `target_cage`'s own address
/// space, or 0 on any rejection (unknown cage, invalid alignment,
/// overflow, exhaustion, or a first-time mapping failure).
/// `cage::reserve_destination` itself never returns 0 on success, so 0 is
/// an unambiguous failure sentinel here -- the caller-side wrapper treats
/// it the same way (see `reserve_destination_buffer` in `lind_syscall.c`).
pub fn reserve_destination_buffer(
    _self_cageid: u64,
    _target_cageid: u64,
    target_cage: u64,
    _arg1cage: u64,
    bytes: u64,
    _arg2cage: u64,
    alignment: u64,
    _arg3cage: u64,
    _arg4: u64,
    _arg4cage: u64,
    _arg5: u64,
    _arg5cage: u64,
    _arg6: u64,
    _arg6cage: u64,
) -> u64 {
    let Ok(bytes) = u32::try_from(bytes) else {
        eprintln!("[3i|reserve_destination_buffer] bytes {bytes} exceeds a u32");
        return 0;
    };
    let Ok(alignment) = u32::try_from(alignment) else {
        eprintln!("[3i|reserve_destination_buffer] alignment {alignment} exceeds a u32");
        return 0;
    };
    match cage::reserve_destination(target_cage, bytes, alignment) {
        Ok(addr) => addr as u64,
        Err(reason) => {
            eprintln!("[3i|reserve_destination_buffer] rejected: {reason:?}");
            0
        }
    }
}

/***************************** register_lib_handler *****************************/

/// Register a library-level 3i handler for a specific (lib_name, symbol_name) in target_cage.
///
/// Stores (lib_name, symbol_name) → (handler_cage_id, handler_fn_ptr) in LIB_HANDLER_TABLE.
/// Portals installed by instance_dylink capture these values at link time and dispatch
/// via dispatch_lib_call, bypassing HANDLERTABLE entirely.
///
/// Arguments (following the make_syscall/GrateTrampolineFn convention):
///   _self_cageid, _target_cageid: injected by make_syscall dispatch, unused here
///   arg1 = target_cage_id  — cage whose library calls are being intercepted
///   arg2 = lib_name_ptr    — host pointer to null-terminated library name string
///   arg3 = symbol_name_ptr — host pointer to null-terminated symbol name string
///   arg4 = handler_cage_id — grate cage that will handle the call
///   arg5 = handler_fn_ptr  — function pointer in the handler cage
///   arg6 = unused
pub fn register_lib_handler(
    _self_cageid: u64,
    _target_cageid: u64,
    target_cage_id: u64,
    _arg1cage: u64,
    lib_name_ptr: u64,
    _arg2cage: u64,
    symbol_name_ptr: u64,
    _arg3cage: u64,
    handler_cage_id: u64,
    _arg4cage: u64,
    handler_fn_ptr: u64,
    _arg5cage: u64,
    _arg6: u64,
    _arg6cage: u64,
) -> i32 {
    if lib_name_ptr == 0 || symbol_name_ptr == 0 {
        eprintln!("[3i|register_lib_handler] null string pointer");
        return -1;
    }

    let lib_name = unsafe {
        match std::ffi::CStr::from_ptr(lib_name_ptr as *const i8).to_str() {
            Ok(s) => s.to_string(),
            Err(_) => {
                eprintln!("[3i|register_lib_handler] invalid lib_name UTF-8");
                return -1;
            }
        }
    };
    let symbol_name = unsafe {
        match std::ffi::CStr::from_ptr(symbol_name_ptr as *const i8).to_str() {
            Ok(s) => s.to_string(),
            Err(_) => {
                eprintln!("[3i|register_lib_handler] invalid symbol_name UTF-8");
                return -1;
            }
        }
    };

    crate::lib_handler_table::register_lib_handler_entry(
        target_cage_id,
        &lib_name,
        &symbol_name,
        handler_cage_id,
        handler_fn_ptr,
    );

    0
}

/***************************** grate errno relay *****************************/

std::thread_local! {
    /// See `take_last_grate_errno`'s doc.
    static LAST_GRATE_ERRNO: std::cell::Cell<Option<i32>> = std::cell::Cell::new(None);
    /// See `take_next_grate_errno_seed`'s doc.
    static NEXT_GRATE_ERRNO_SEED: std::cell::Cell<Option<i32>> = std::cell::Cell::new(None);
}

/// Record the caller's errno value from just before a grate call, so the
/// grate worker can seed its own errno with it before invoking the real
/// function. Without this, the grate's errno is a separate, independently
/// persisted value that never gets the caller's own `errno = 0` (or
/// whatever) reset applied to it -- so a *previous*, unrelated interposed
/// call that happened to set the grate's errno would otherwise leak into
/// every later call that doesn't itself touch errno, clobbering the
/// caller's own reset. Seeding makes each dispatched call start from the
/// same errno baseline a native, uninterposed call would have.
///
/// Called by the lib-call portal (see wasmtime's `linker.rs::
/// instance_dylink`) right before `dispatch_lib_call`, mirroring
/// `set_last_grate_errno`'s call site on the way out.
pub fn set_next_grate_errno_seed(value: Option<i32>) {
    NEXT_GRATE_ERRNO_SEED.with(|c| c.set(value));
}

/// Take the errno seed recorded for the call about to be dispatched, if the
/// caller exposed `__errno_location`. Called by the grate worker
/// (`wasmtime-lind-3i`) immediately before invoking the grate's entry point.
pub fn take_next_grate_errno_seed() -> Option<i32> {
    NEXT_GRATE_ERRNO_SEED.with(|c| c.take())
}

/// Record the callee-side (grate) errno value observed immediately after a
/// grate call, for later collection by the caller-side lib-call portal (see
/// wasmtime's `linker.rs::instance_dylink`). `None` means the grate does not
/// expose `__errno_location` (or the call didn't reach it), so there is
/// nothing to propagate.
///
/// Called by the runtime's grate worker (`wasmtime-lind-3i`) right after
/// invoking the grate's entry point, since that is the only place with
/// direct access to the grate's own `__errno_location` at the right moment
/// -- its worker lease is still held, so no other call can have run in
/// between.
pub fn set_last_grate_errno(value: Option<i32>) {
    LAST_GRATE_ERRNO.with(|c| c.set(value));
}

/// Take the errno value recorded by the most recent grate call on this
/// thread, if the callee grate exposed `__errno_location`.
///
/// errno is ambient, per-cage TLS state invisible to marshal-infer's
/// per-function spec -- unlike explicit pointer/return arguments,
/// `dispatch_lib_call` never shadow-copies it, so an interposed call that
/// sets errno inside the grate's own address space would otherwise leave
/// the caller's errno untouched.
///
/// This is threaded out-of-band via a thread-local because grate calls
/// return through an opaque, shared `extern "C"` trampoline chain (also used
/// by ordinary syscall interposition) that cannot carry a second return
/// value without widening that ABI; grate calls are synchronous and
/// thread-confined, so a thread-local round-trips safely as long as the
/// caller reads it immediately after the matching `dispatch_lib_call`
/// returns (which the lib-call portal does).
pub fn take_last_grate_errno() -> Option<i32> {
    LAST_GRATE_ERRNO.with(|c| c.take())
}

/***************************** dispatch_lib_call *****************************/

/// Invoke a library-level 3i handler directly, bypassing HANDLERTABLE.
///
/// Called by portal closures installed by instance_dylink. The portal captures
/// (handler_cage_id, fn_ptr) at link time from LIB_HANDLER_TABLE, so this function
/// applies the same grate dispatch path as make_syscall without a HANDLERTABLE lookup.
pub fn dispatch_lib_call(
    handler_cage_id: u64,
    fn_ptr: u64,
    arg1: u64,
    arg1_cageid: u64,
    arg2: u64,
    arg2_cageid: u64,
    arg3: u64,
    arg3_cageid: u64,
    arg4: u64,
    arg4_cageid: u64,
    arg5: u64,
    arg5_cageid: u64,
    arg6: u64,
    arg6_cageid: u64,
) -> i64 {
    let cage_dead = with_cage(handler_cage_id, |grate| {
        grate
            .grate_inflight
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if grate.is_dead.load(std::sync::atomic::Ordering::Acquire) {
            grate
                .grate_inflight
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            return -(Errno::ESRCH as i64);
        }
        0
    });
    if cage_dead != Some(0) {
        return -(Errno::ESRCH as i64);
    }

    let result = _call_grate_func(
        handler_cage_id,
        fn_ptr,
        arg1,
        arg1_cageid,
        arg2,
        arg2_cageid,
        arg3,
        arg3_cageid,
        arg4,
        arg4_cageid,
        arg5,
        arg5_cageid,
        arg6,
        arg6_cageid,
    );

    with_cage(handler_cage_id, |grate| {
        grate
            .grate_inflight
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    });

    result.unwrap_or(-(Errno::ESRCH as i64))
}
