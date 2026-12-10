use crate::threei_const;
use arc_swap::ArcSwap;
use std::cell::RefCell;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use sysdefs::constants::lind_platform_const;
use sysdefs::lind_log;

/// HANDLERTABLE:
/// A nested hash map used to define fine-grained per-syscall interposition rules.
///
/// <self_cageid, <callnum, <dest_grateid, in_grate_addr>>>
/// Keys are the IDs of the cages whose syscalls are interposed; each value is a
/// HashMap keyed by callnum whose values map the destination grate ID to the
/// handler function address inside that grate (a single entry per callnum).
type TargetCageMap = HashMap<u64, u64>; // Maps dest_grateid to destfunc in grate addr
type CallnumMap = HashMap<u64, TargetCageMap>; // Maps targetcallnum to TargetCageMap
type CageHandlerTable = HashMap<u64, CallnumMap>; // Maps self_cageid to CallnumMap

lazy_static::lazy_static! {
    // <self_cageid, <callnum, <dest_grateid, in_grate_addr>>>
    pub static ref HANDLERTABLE: Mutex<CageHandlerTable> = Mutex::new(HashMap::new());
}

/// Lookup result for one callnum: `None` = not registered, `Some(None)` = registered
/// with no handler left, `Some(Some((dest_grateid, in_grate_addr)))` = the handler.
type CallEntry = Option<Option<(u64, u64)>>;

/// Callnums below this are stored in a flat array, so dispatch does no hashing.
const DIRECT_CALLNUMS: u64 = 1024;

/// Immutable per-cage view of HANDLERTABLE.
struct CallSnapshot {
    direct: Vec<CallEntry>,
    other: HashMap<u64, Option<(u64, u64)>>,
}

impl CallSnapshot {
    fn build(call_map: &CallnumMap) -> Self {
        let len = call_map
            .keys()
            .filter(|n| **n < DIRECT_CALLNUMS)
            .max()
            .map_or(0, |n| *n as usize + 1);
        let mut direct = vec![None; len];
        let mut other = HashMap::new();
        for (callnum, targets) in call_map {
            let handler = targets.iter().next().map(|(g, a)| (*g, *a));
            if *callnum < DIRECT_CALLNUMS {
                direct[*callnum as usize] = Some(handler);
            } else {
                other.insert(*callnum, handler);
            }
        }
        Self { direct, other }
    }

    #[inline]
    fn get(&self, callnum: u64) -> CallEntry {
        match self.direct.get(callnum as usize) {
            Some(entry) => *entry,
            None => self.other.get(&callnum).copied(),
        }
    }
}

type TableSnapshot = HashMap<u64, Arc<CallSnapshot>>;

lazy_static::lazy_static! {
    // Syscall dispatch reads this without taking the HANDLERTABLE mutex.
    static ref SNAPSHOT: ArcSwap<TableSnapshot> = ArcSwap::from_pointee(HashMap::new());
}

/// Bumped after every snapshot change; per-thread caches older than this are refreshed.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// (generation, cageid, table). A few entries so a thread alternating between a cage
/// and the grates it calls into does not thrash.
type CacheEntry = Option<(u64, u64, Arc<CallSnapshot>)>;
const CACHE_ENTRIES: usize = 4;

thread_local! {
    static CACHE: RefCell<([CacheEntry; CACHE_ENTRIES], usize)> =
        const { RefCell::new(([None, None, None, None], 0)) };
}

/// Republishes the read snapshot for `cages`. The caller must hold the HANDLERTABLE lock.
fn publish_cages(table: &CageHandlerTable, cages: &[u64]) {
    let mut next: TableSnapshot = (**SNAPSHOT.load()).clone();
    for cage in cages {
        match table.get(cage) {
            Some(call_map) => {
                next.insert(*cage, Arc::new(CallSnapshot::build(call_map)));
            }
            None => {
                next.remove(cage);
            }
        }
    }
    SNAPSHOT.store(Arc::new(next));
    GENERATION.fetch_add(1, Ordering::Release);
}

/// Empties the handler table and its read snapshot. Used by tests and benchmarks.
pub fn clear_handler_table() {
    let mut table = HANDLERTABLE.lock().unwrap();
    table.clear();
    SNAPSHOT.store(Arc::new(HashMap::new()));
    GENERATION.fetch_add(1, Ordering::Release);
}

/// Looks up (self_cageid, syscall_num) in this thread's cache, refreshing it from SNAPSHOT
/// on a miss. Panics if the cage has no handler table.
#[inline]
fn lookup_entry(self_cageid: u64, syscall_num: u64, target_cageid: u64) -> CallEntry {
    let generation = GENERATION.load(Ordering::Acquire);
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        for (g, cage, calls) in cache.0.iter().flatten() {
            if *g == generation && *cage == self_cageid {
                return calls.get(syscall_num);
            }
        }

        let snapshot = SNAPSHOT.load();
        let calls = snapshot.get(&self_cageid).cloned().unwrap_or_else(|| {
            panic!(
                "[3i|_get_handler] no handler table for self_cageid: {} (syscall_num={}, target_cageid={})",
                self_cageid, syscall_num, target_cageid
            )
        });
        let entry = calls.get(syscall_num);
        let idx = cache.1;
        cache.0[idx] = Some((generation, self_cageid, calls));
        cache.1 = (idx + 1) % CACHE_ENTRIES;
        entry
    })
}

/// Helper function for debugging.
/// Prints the current contents of `HANDLERTABLE` in a readable format
/// to help inspect cage–callnum–target mappings during development.
pub fn print_handler_table() {
    let table = HANDLERTABLE.lock().unwrap();
    lind_log!(THREEI, "=== HANDLERTABLE ===");
    for (self_cageid, callnum_map) in table.iter() {
        lind_log!(THREEI, "CageID: {}", self_cageid);
        for (callnum, target_map) in callnum_map.iter() {
            lind_log!(THREEI, "  Callnum: {}", callnum);
            for (dest_grateid, in_grate_addr) in target_map.iter() {
                lind_log!(
                    THREEI,
                    "    dest_grateid: {} -> in_grate_addr: {}",
                    dest_grateid,
                    in_grate_addr
                );
            }
        }
    }
    lind_log!(THREEI, "====================");
}

/// Checks if a given cage has any registered syscall handlers in HANDLERTABLE.
///
/// ## Arguments:
/// - cageid: The ID of the cage to check.
///
/// ## Returns:
/// true if the cage has at least one handler registered.
/// false otherwise.
pub fn _check_cage_handler_exists(cageid: u64) -> bool {
    let handler_table = HANDLERTABLE.lock().unwrap();
    handler_table.contains_key(&cageid)
}

/// Lookup the interposed handler for a given (self_cageid, syscall_num).
///
/// 1. The lookup path is:
///        HANDLERTABLE[self_cageid][syscall_num]
///
/// 2. The registration logic guarantees that for a given (cageid, syscall_num)
/// pair there will be only one handler stored in the map. Thus we can
/// directly retrieve the first entry here.
///
/// ## Arguments:
/// - `self_cageid`: The ID of the calling cage (the one executing the syscall).
/// - `syscall_num`: The number of the syscall being invoked.
/// - `target_cageid`: The ID of the target cage for the syscall. Not used for
/// the lookup itself; only included in panic diagnostics.
///
/// ## Returns:
///     Some((dest_grateid, in_grate_addr))
///
/// ## Panics:
///     - If no entry exists for `self_cageid`.
///     - If no entry exists for `syscall_num`.
pub fn _get_handler(self_cageid: u64, syscall_num: u64, target_cageid: u64) -> Option<(u64, u64)> {
    // Registration keeps a single handler per (self_cageid, syscall_num) pair,
    // which is the one the snapshot stores.
    lookup_entry(self_cageid, syscall_num, target_cageid).unwrap_or_else(|| {
        panic!(
            "[3i|_get_handler] no handler for syscall_num: {} in self_cageid: {} (target_cageid={})",
            syscall_num, self_cageid, target_cageid
        )
    })
}

/// Removes **ALL** handler entries across all cages that point to a specific grateid.
///
/// Mutates the HANDLERTABLE by removing all handler mappings that route to this grate,
/// cleaning up stale references after removal or teardown.
///
/// ## Arguments:
/// - grateid: The ID of the grate to purge from the HANDLERTABLE.
///
/// ## Returns:
/// None.
///
/// todo: a more efficient way to do clean up
pub fn _rm_grate_from_handler(grateid: u64) {
    let mut table = HANDLERTABLE.lock().unwrap();
    let mut changed = Vec::new();
    for (cageid, callmap) in table.iter_mut() {
        let mut touched = false;
        for (_, target_map) in callmap.iter_mut() {
            let before = target_map.len();
            target_map.retain(|dest_grateid, _| *dest_grateid != grateid);
            touched |= target_map.len() != before;
        }
        if touched {
            changed.push(*cageid);
        }
    }
    if !changed.is_empty() {
        publish_cages(&table, &changed);
    }
}

/// Removes **all** handler mappings registered under a given cage.
///
/// This function deletes the entire entry for the specified `cageid` in the
/// global `HANDLERTABLE`. After this call, the cage will have no syscall
/// interposition rules associated with it.
///
/// ## Arguments:
/// - `cageid`: The ID of the cage to remove.
///
/// ## Returns:
/// None.
pub fn _rm_cage_from_handler(cageid: u64) {
    // Remove cage's own handler table if it exists
    let mut handler_table = HANDLERTABLE.lock().unwrap();
    if handler_table.remove(&cageid).is_some() {
        publish_cages(&handler_table, &[cageid]);
    }
}

/// Actual implementation of register_handler.
/// See comments in threei.rs for details of high-level design.
///
/// ## Implementation details:
///
/// This function supports two distinct behaviors according to the value of
/// `handlefunccage`.
///
/// Case 1: Remove handler for (targetcage, targetcallnum)
///
/// If `handlefunccage` equals `THREEI_DEREGISTER`, the entire syscall entry
/// under `(targetcage, targetcallnum)` is removed. This means that all registered
/// target cages for this syscall are cleared at once. After removal, the code
/// performs structural cleanup so that empty intermediate maps are deleted in
/// order to keep the table compact and avoid stale containers.
///
/// NOTE: If the caller intends to remove only a specific target cage for this syscall,
/// they must be sure they also register the desired handler for the target cage(s).
/// Otherwise, the upcoming syscall from the cage will cause a panic due to missing handler.
///
/// Case 2: Register or overwrite handler
///
/// In all other cases, the function performs registration or overwrite. The
/// `(targetcage, targetcallnum)` containers are created if they do not already
/// exist. The handler is then inserted into the innermost map, replacing any
/// previous handler registered for the same `handlefunccage`. This ensures that RAWPOSIX
/// behaves strictly as a fallback dispatch target and does not shadow a more specific
/// interposed grate handler.
///
/// At the moment, all glibc-originated cage syscalls issued through
/// `MAKE_LEGACY_SYSCALL` unconditionally set the target cage ID to
/// `self_cageid`. From the perspective of the glibc cage, every
/// syscall is therefore dispatched toward RAWPOSIX by default. This
/// means that even if a grate has already registered an interposed
/// handler for a given `(targetcage, syscall)`, the cage itself has no
/// prior knowledge of that registration. The grate knows, and 3i knows,
/// but the cage does not.
///
/// As a result, when the syscall reaches 3i, distinguishing the true
/// intended target becomes difficult. The original target cage was set
/// to self_cageid by glibc, and no additional metadata is available at the
/// call site to indicate that a non-RAWPOSIX grate handler should be
/// preferred. One possible strategy would be to infer intent based on
/// the number of registered handlers, for example choosing a non-RAWPOSIX
/// handler whenever more than one entry exists.
///
/// To reduce complexity and avoid ambiguous runtime inference, we adopt
/// a simpler registration policy. Whenever a specific grate handler is
/// registered for a `(targetcage, syscall)` pair any entry is removed and
/// replaced. By enforcing this rule at registration time, we eliminate
/// the need for complicated dispatch disambiguation logic later in 3i
/// and keep the runtime decision path deterministic and structurally clean.
pub fn register_handler_impl(
    targetcage: u64,
    targetcallnum: u64,
    handlefunccage: u64,
    in_grate_fn_ptr_u64: u64,
) -> i32 {
    let mut table = HANDLERTABLE.lock().expect("HANDLERTABLE mutex poisoned");

    // Case 1: Remove syscall mapping for a given (targetcage, targetcallnum)
    // If `handlefunccage == THREEI_DEREGISTER`, remove the entire callnum entry
    // for the given (targetcage, targetcallnum).
    if handlefunccage == threei_const::THREEI_DEREGISTER {
        if let Some(call_map) = table.get_mut(&targetcage) {
            call_map.remove(&targetcallnum);

            if call_map.is_empty() {
                table.remove(&targetcage);
            }
            publish_cages(&table, &[targetcage]);
        }
        return 0;
    }

    // Case 2: Register or overwrite handler
    let call_map = table.entry(targetcage).or_insert_with(HashMap::new);
    let target_map = call_map.entry(targetcallnum).or_insert_with(HashMap::new);

    // Each (targetcage, targetcallnum) pair keeps only one handler entry,
    // so we clear any existing mapping and replace it directly.
    target_map.clear();

    target_map.insert(handlefunccage, in_grate_fn_ptr_u64);

    publish_cages(&table, &[targetcage]);

    0
}

/// Actual implementation of copy_handler_table_to_cage.
/// See comments in threei.rs for details.
pub fn copy_handler_table_to_cage_impl(srccage: u64, targetcage: u64) -> u64 {
    let mut handler_table = HANDLERTABLE.lock().unwrap();

    // If srccage has a handler table, clones its contents into targetcage.
    // Overwrites any existing handlers in the target.
    if let Some(src_entry) = handler_table.get(&srccage).cloned() {
        handler_table.insert(targetcage, HashMap::new()); // overwrite whole target
        let target_entry = handler_table.get_mut(&targetcage).unwrap();
        for (callnum, callnum_map) in src_entry {
            let target_callnum_map = target_entry.entry(callnum).or_insert_with(HashMap::new);
            for (handlefunccage, in_grate_addr) in callnum_map {
                // If not already present, insert
                target_callnum_map
                    .entry(handlefunccage)
                    .or_insert(in_grate_addr);
            }
        }
        publish_cages(&handler_table, &[targetcage]);
        0
    } else {
        lind_log!(
            THREEI,
            "[3i|copy_handler_table_to_cage] srccage {} has no handler table",
            srccage
        );
        threei_const::ELINDAPIABORTED // treat missing src table as an error
    }
}
