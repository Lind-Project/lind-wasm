//! Destination buffer allocation: a per-cage scratch region that code
//! acting on behalf of ONE cage can reserve space from, inside a
//! DIFFERENT (destination) cage's own address space, to copy
//! pointer-bearing data into before invoking a function there with
//! pointers valid in that destination.
//!
//! This module provides only the backing mapping and the checked
//! bump-allocation reservation primitive. It has no knowledge of
//! callbacks, marshalling, or extent expressions -- callers decide how
//! many bytes they need and in which cage; this module only hands out
//! disjoint, readable/writable regions of that cage's own wasm32 address
//! space, and only ever grows that region's bookkeeping monotonically
//! (no reservation is ever individually released).
//!
//! This is a SEPARATE arena from the guest-side local marshalling arena
//! (`tests/grate-tests/lib-interpose/lind_marshal.h`'s
//! `_lind_marshal_arena`): that one is guest-owned, stub-local scratch,
//! reset to zero at every adapter entry/exit; this one is runtime-owned,
//! keyed by the DESTINATION cage, and never reset except at cage-image
//! teardown. The two must never share a cursor or address range.
//!
//! Reservation is not safe against concurrent use of the SAME destination
//! cage from multiple OS threads (see `create_arena_mapping`'s own doc);
//! the per-cage lock in `reserve_destination` only serializes this
//! module's own callers against each other, not against an unrelated
//! `mmap`/`brk` on that cage.

use std::env;

use sysdefs::constants::fs_const::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, PAGESHIFT, PAGESIZE, PROT_READ, PROT_WRITE,
};

use crate::cage::{get_cage, Cage};
use crate::memory::vmmap::{MemoryBackingType, VmmapOps};

/// An engineering starting point, not a measured workload requirement.
/// Overridable via `LIND_DESTINATION_ARENA_CAPACITY` (bytes) so a test can
/// exercise exhaustion without a long-running workload, or a real
/// deployment can raise it once 16 MiB proves too small -- unlike a
/// safety ceiling meant to bound unbounded growth, this knob only sizes a
/// single, otherwise-unchanged bump allocator, so there is no reason to
/// clamp it to the default in either direction.
pub const DEFAULT_DESTINATION_ARENA_CAPACITY: u32 = 16 * 1024 * 1024;
const DESTINATION_ARENA_CAPACITY_ENV: &str = "LIND_DESTINATION_ARENA_CAPACITY";

fn configured_destination_arena_capacity() -> u32 {
    env::var(DESTINATION_ARENA_CAPACITY_ENV)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|bytes| *bytes > 0)
        .unwrap_or(DEFAULT_DESTINATION_ARENA_CAPACITY)
}

/// Why a `reserve_destination` call failed. Each variant names the exact
/// condition that failed, mirroring the rest of this codebase's convention
/// of a specific, checkable rejection reason rather than a single generic
/// error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationReserveError {
    /// `cageid` names no live cage.
    UnknownCage,
    /// `alignment` is zero, not a power of two, or exceeds this first
    /// implementation's supported bound (the host page size).
    InvalidAlignment,
    /// Aligning the arena's cursor, or adding the requested size to it,
    /// would overflow the arena's own 32-bit address space.
    Overflow,
    /// The arena does not have enough remaining capacity for this
    /// reservation after alignment padding. The cursor is left unchanged.
    Exhausted,
    /// The arena's one-time backing mapping could not be created (the
    /// destination cage's address space had no room for it, or the host
    /// `mmap` call itself failed).
    MappingFailed,
}

/// One destination cage's own lazily-created scratch region. Created on
/// the first `reserve_destination` call that targets this cage, with a
/// fixed size and address for its entire lifetime -- it is never grown,
/// relocated, or wrapped. Reservations are bump-allocated and never
/// individually released; `used` is a monotonic high-water mark.
#[derive(Debug, Clone, Copy)]
pub struct DestinationArena {
    /// wasm32 guest address of the arena's first byte. Fixed for the
    /// arena's entire lifetime.
    base: u32,
    /// Total bytes reserved for this arena's one backing mapping.
    capacity: u32,
    /// Bytes already handed out, including alignment padding. Monotonic
    /// within one image: nothing resets it while the image that created it
    /// is still running, including a successful fork (the child gets an
    /// independent copy of this same value). `exec_syscall` discards the
    /// whole record, since the new image's vmmap no longer has any entry
    /// for it.
    used: u32,
}

impl DestinationArena {
    /// Bytes still available for a future reservation. Exposed for
    /// tests/debug reporting only -- `reserve_destination` is the only
    /// supported way to consume this capacity.
    pub fn remaining(&self) -> u32 {
        self.capacity - self.used
    }
}

/// Creates this destination cage's one backing mapping, sized to
/// `capacity` bytes, and registers it in the cage's own `vmmap` exactly
/// the way an ordinary anonymous `mmap()` syscall would (private,
/// read/write, non-executable) -- see `rawposix::fs_calls::mmap_syscall`
/// for the equivalent guest-facing path this mirrors. A cage's wasm32
/// address range is reserved-but-unbacked host address space until
/// something maps real pages into it (`fork_vmmap`, in this same module,
/// relies on the same fact: it treats a region's protection as `PROT_NONE`
/// by default and `mprotect`s it before touching it), so this must
/// perform a real host `mmap`, not just update `vmmap`'s bookkeeping.
///
/// Not safe against a concurrent, unrelated `mmap`/`brk` on this SAME
/// cage from another OS thread: the gap search below runs under a read
/// lock that is released before the real `mmap` call, so such a call
/// could pick the same gap before this one registers it. Callers must
/// not invoke this concurrently with other address-space mutation on the
/// same destination cage.
fn create_arena_mapping(cage: &Cage, capacity: u32) -> Result<u32, DestinationReserveError> {
    let npages = (capacity as u64).div_ceil(PAGESIZE as u64) as u32;

    let vmmap = cage.vmmap.read();
    let space = vmmap
        .find_map_space(npages, 1)
        .ok_or(DestinationReserveError::MappingFailed)?;
    let useraddr = (space.start() << PAGESHIFT) as u32;
    let sysaddr = vmmap.user_to_sys(useraddr);
    drop(vmmap);

    if useraddr == 0 {
        // Defensive: callers rely on 0 meaning "no reservation was made"
        // (see `reserve_destination`'s own doc). `find_map_space` biases
        // toward the high end of a gap and a live cage already has other
        // regions mapped below it, so this should never actually trigger.
        return Err(DestinationReserveError::MappingFailed);
    }

    // SAFETY: `sysaddr` was translated from a user address this cage's
    // own vmmap, under a read lock now released, reported as free. No
    // other mutation of this cage's address space is assumed to be
    // running concurrently (see this function's own doc). `MAP_FIXED`
    // here creates a fresh anonymous mapping at that exact host address
    // rather than relying on any existing protection state.
    let mapped = unsafe {
        libc::mmap(
            sysaddr as *mut libc::c_void,
            npages as usize * PAGESIZE as usize,
            PROT_READ | PROT_WRITE,
            (MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS) as i32,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(DestinationReserveError::MappingFailed);
    }

    let mut vmmap = cage.vmmap.write();
    vmmap
        .add_entry_with_overwrite(
            useraddr >> PAGESHIFT,
            npages,
            PROT_READ | PROT_WRITE,
            PROT_READ | PROT_WRITE,
            (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as i32,
            MemoryBackingType::Anonymous,
            0,
            0,
            cage.cageid,
        )
        .map_err(|_| DestinationReserveError::MappingFailed)?;

    Ok(useraddr)
}

/// Reserves `bytes` (aligned to `alignment`) of readable/writable,
/// non-executable storage inside `cageid`'s own wasm32 address space,
/// creating that cage's destination arena on first use. The caller may be
/// running on behalf of a DIFFERENT cage entirely (e.g. a callback proxy
/// resolving storage in the cage that owns the real callback) -- this
/// function does not care who is asking, only which cage the reservation
/// lands in; the caller is responsible for having already established
/// that `cageid` is the correct destination for this request.
///
/// `bytes == 0` still reserves a minimum one-byte placeholder rather than
/// returning the arena's current cursor unchanged, so a non-null,
/// zero-length request gets its own distinct nonzero address (transferring
/// zero bytes through it is the caller's job, not this function's). Pass
/// no call at all for a genuinely NULL pointer -- this function has no
/// "null" concept of its own.
///
/// Returns `Err` -- leaving the arena's cursor, the cage's vmmap, and (for
/// a cage with no arena yet) the cage's `destination_arena` slot itself
/// completely unchanged -- without ever returning a 0 address, so a
/// caller can always distinguish success from failure by the `Result`
/// alone and never needs to special-case a returned 0 as failure. This
/// holds even for the very first reservation a cage ever receives: an
/// oversized initial request is rejected before any backing mapping is
/// created, not after.
pub fn reserve_destination(
    cageid: u64,
    bytes: u32,
    alignment: u32,
) -> Result<u32, DestinationReserveError> {
    if alignment == 0 || !alignment.is_power_of_two() || alignment > PAGESIZE {
        return Err(DestinationReserveError::InvalidAlignment);
    }
    let cage = get_cage(cageid).ok_or(DestinationReserveError::UnknownCage)?;
    let bytes = bytes.max(1);

    let mut slot = cage.destination_arena.lock();
    let (capacity, used) = match slot.as_ref() {
        Some(arena) => (arena.capacity, arena.used),
        None => (configured_destination_arena_capacity(), 0),
    };

    // Computed against `capacity`/`used` alone, before touching the real
    // mapping or `*slot`: a request that could never fit is rejected here,
    // so a cage's first-ever call to this function never creates a
    // mapping or publishes an arena it immediately turns out not to need.
    let aligned_used = used
        .checked_add(alignment - 1)
        .map(|padded| padded & !(alignment - 1))
        .ok_or(DestinationReserveError::Overflow)?;
    let new_used = aligned_used
        .checked_add(bytes)
        .ok_or(DestinationReserveError::Overflow)?;
    if new_used > capacity {
        return Err(DestinationReserveError::Exhausted);
    }

    if slot.is_none() {
        let base = create_arena_mapping(&cage, capacity)?;
        *slot = Some(DestinationArena {
            base,
            capacity,
            used: 0,
        });
    }
    let arena = slot.as_mut().expect("just created above if it was None");
    let addr = arena
        .base
        .checked_add(aligned_used)
        .ok_or(DestinationReserveError::Overflow)?;

    arena.used = new_used;
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cage::{add_cage, cagetable_init, remove_cage};
    use crate::memory::vmmap::Vmmap;
    use crate::timer::IntervalTimer;
    use dashmap::DashMap;
    use parking_lot::{Mutex, RwLock};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::Arc;
    use std::sync::Once;

    static INIT: Once = Once::new();

    /// Bytes of real host virtual address space reserved per test cage.
    /// Every test's capacity fits in one page; this just needs enough
    /// headroom above that for `find_map_space` to have room to work in.
    const TEST_RESERVATION_SIZE: usize = 1 << 20;

    /// Owns one test cage's independent host address range for the
    /// duration of a test. Each test cage gets ITS OWN real `mmap`
    /// reservation as its `base_address`, rather than cages sharing one
    /// arbitrary fixed address: `reserve_destination`'s production path
    /// ends in a real `MAP_FIXED` `mmap`, which silently replaces
    /// whatever was already mapped at that host address -- two test cages
    /// that shared a base would alias the SAME real memory, making any
    /// one cage's write visible (and overwritable) through every other
    /// cage's reservations. `Drop` unmaps the reservation and removes the
    /// cage so one test's address range is never still live, or its
    /// cageid still occupied, when a later test runs.
    struct TestCage {
        cageid: u64,
        reservation: *mut libc::c_void,
    }

    impl TestCage {
        fn new(cageid: u64) -> Self {
            INIT.call_once(cagetable_init);
            let reservation = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    TEST_RESERVATION_SIZE,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(
                reservation,
                libc::MAP_FAILED,
                "failed to reserve a private host address range for the test cage"
            );

            let test_cage = Cage {
                cageid,
                parent: 0,
                cwd: RwLock::new(Arc::new(PathBuf::from("/"))),
                rev_shm: Mutex::new(Vec::new()),
                signalhandler: DashMap::new(),
                sigset: AtomicU64::new(0),
                pending_signals: RwLock::new(vec![]),
                epoch_handler: DashMap::new(),
                os_tid_map: DashMap::new(),
                main_threadid: RwLock::new(0),
                interval_timer: IntervalTimer::new(cageid),
                zombies: RwLock::new(vec![]),
                child_num: AtomicU64::new(0),
                vmmap: RwLock::new(Vmmap::new()),
                final_exit_status: RwLock::new(None),
                exit_group_initiated: AtomicBool::new(false),
                is_dead: AtomicBool::new(false),
                grate_inflight: AtomicU64::new(0),
                destination_arena: Mutex::new(None),
            };
            {
                let mut vmmap = test_cage.vmmap.write();
                vmmap.set_base_address(reservation as usize);
                // Confine this cage's address space to the range actually
                // reserved above, rather than the real 4 GiB default: the
                // reservation is deliberately small, and `find_map_space`
                // must never be allowed to pick an address outside it.
                // `end_address` is in PAGES, not bytes -- `find_map_space`
                // and friends all index by page number.
                vmmap.end_address = (TEST_RESERVATION_SIZE >> PAGESHIFT) as u32;
            }
            add_cage(cageid, test_cage);

            TestCage {
                cageid,
                reservation,
            }
        }

        /// Panics if `[addr, addr + len)` falls outside this cage's own
        /// real `mmap` reservation. A returned `reserve_destination`
        /// address is trusted to stay inside `end_address` only because
        /// this fixture set that bound to match the real reservation
        /// correctly; asserting it here catches a future mismatch between
        /// the two before a raw write below would otherwise silently
        /// corrupt memory outside this test's own mapping.
        fn assert_within_reservation(&self, addr: u32, len: u32) {
            assert!(
                (addr as u64) + (len as u64) <= TEST_RESERVATION_SIZE as u64,
                "address {addr:#x} (+{len} byte(s)) falls outside cage {}'s \
                 {TEST_RESERVATION_SIZE:#x}-byte reservation",
                self.cageid
            );
        }
    }

    impl Drop for TestCage {
        fn drop(&mut self) {
            remove_cage(self.cageid);
            unsafe {
                libc::munmap(self.reservation, TEST_RESERVATION_SIZE);
            }
        }
    }

    fn with_capacity<R>(bytes: u32, f: impl FnOnce() -> R) -> R {
        std::env::set_var(DESTINATION_ARENA_CAPACITY_ENV, bytes.to_string());
        let result = f();
        std::env::remove_var(DESTINATION_ARENA_CAPACITY_ENV);
        result
    }

    #[test]
    #[serial_test::serial]
    fn unknown_cage_is_rejected() {
        let _cage = TestCage::new(101);
        assert_eq!(
            reserve_destination(1_999_999, 16, 8),
            Err(DestinationReserveError::UnknownCage)
        );
    }

    #[test]
    #[serial_test::serial]
    fn invalid_alignment_is_rejected() {
        let _cage = TestCage::new(102);
        for bad in [0u32, 3, 5, PAGESIZE * 2] {
            assert_eq!(
                reserve_destination(102, 16, bad),
                Err(DestinationReserveError::InvalidAlignment),
                "alignment {bad} should have been rejected"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn exact_fit_succeeds_and_consumes_all_capacity() {
        let _cage = TestCage::new(103);
        with_capacity(64, || {
            let addr = reserve_destination(103, 64, 8).expect("exact-fit reservation");
            assert_ne!(addr, 0);
            assert_eq!(
                reserve_destination(103, 1, 1),
                Err(DestinationReserveError::Exhausted),
                "capacity was exactly consumed by the first reservation"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn alignment_padding_advances_the_cursor() {
        let _cage = TestCage::new(104);
        with_capacity(64, || {
            let first = reserve_destination(104, 1, 1).expect("first reservation");
            // The next reservation asks for 16-byte alignment; the cursor
            // sits at `first + 1`, which is not 16-aligned, so the second
            // address must be strictly greater than `first + 1` to prove
            // padding was actually inserted rather than silently
            // misaligning the result.
            let second = reserve_destination(104, 1, 16).expect("second reservation");
            assert!(
                second > first + 1,
                "expected alignment padding between reservations"
            );
            assert_eq!(second % 16, 0, "second address must be 16-byte aligned");
        });
    }

    #[test]
    #[serial_test::serial]
    fn exhaustion_leaves_the_cursor_unchanged() {
        let _cage = TestCage::new(105);
        with_capacity(32, || {
            let first = reserve_destination(105, 16, 1).expect("fits in 32 bytes");
            assert_eq!(
                reserve_destination(105, 100, 1),
                Err(DestinationReserveError::Exhausted)
            );
            // The failed reservation above must not have advanced the
            // cursor: a reservation that fits in the remaining 16 bytes
            // should still succeed, and must land immediately after
            // `first`, not after the rejected 100-byte request.
            let third = reserve_destination(105, 8, 1).expect("remaining capacity intact");
            assert_eq!(
                third,
                first + 16,
                "rejected reservation must not have consumed any capacity"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn zero_length_reserves_a_nonzero_placeholder() {
        let _cage = TestCage::new(106);
        with_capacity(64, || {
            let a = reserve_destination(106, 0, 1).expect("zero-length placeholder");
            assert_ne!(a, 0);
            let b = reserve_destination(106, 0, 1).expect("second zero-length placeholder");
            assert_ne!(
                a, b,
                "each zero-length placeholder must still consume distinct capacity"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn overflow_is_rejected_without_a_real_multi_gib_mapping() {
        let _cage = TestCage::new(107);
        // A tiny real arena (so the test stays fast), but a request whose
        // SIZE alone overflows a 32-bit cursor once added to the current
        // (non-zero) `used` -- proving the overflow check runs on the
        // actual running total, not just on `bytes` in isolation.
        with_capacity(64, || {
            reserve_destination(107, 8, 1).expect("prime the arena with a nonzero cursor");
            assert_eq!(
                reserve_destination(107, u32::MAX, 1),
                Err(DestinationReserveError::Overflow)
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn lazily_created_once_and_reused_across_calls() {
        let _cage = TestCage::new(108);
        with_capacity(64, || {
            let first = reserve_destination(108, 4, 4).expect("creates the arena");
            let second = reserve_destination(108, 4, 4).expect("reuses the same arena");
            assert_eq!(
                first & !(PAGESIZE - 1),
                second & !(PAGESIZE - 1),
                "both reservations must land in the same backing mapping"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn oversized_first_request_never_creates_an_arena() {
        let cageid = 109;
        let _cage = TestCage::new(cageid);
        with_capacity(64, || {
            assert_eq!(
                reserve_destination(cageid, 65, 1),
                Err(DestinationReserveError::Exhausted)
            );
            let cage = get_cage(cageid).expect("test cage still exists");
            assert!(
                cage.destination_arena.lock().is_none(),
                "a request that could never fit must not publish an arena"
            );
            assert!(
                cage.vmmap.read().entries.iter().next().is_none(),
                "a request that could never fit must not register a vmmap entry"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn two_cages_have_independent_writable_backing() {
        let cage_a = 110;
        let cage_b = 111;
        let _cage_a = TestCage::new(cage_a);
        let _cage_b = TestCage::new(cage_b);
        with_capacity(64, || {
            let addr_a = reserve_destination(cage_a, 1, 1).expect("cage A reservation");
            let addr_b = reserve_destination(cage_b, 1, 1).expect("cage B reservation");
            _cage_a.assert_within_reservation(addr_a, 1);
            _cage_b.assert_within_reservation(addr_b, 1);

            let sys_a = get_cage(cage_a).unwrap().vmmap.read().user_to_sys(addr_a);
            let sys_b = get_cage(cage_b).unwrap().vmmap.read().user_to_sys(addr_b);

            // SAFETY: both addresses were just returned by a successful
            // reservation into this test's own, independently `mmap`'d
            // host ranges (see `TestCage`), confirmed in-bounds above,
            // each large enough for this one-byte write.
            unsafe {
                *(sys_a as *mut u8) = 0x5a;
                *(sys_b as *mut u8) = 0x00;
            }

            // Cage B's own write must never be visible through cage A's
            // address: if the two cages' backing mappings aliased the
            // same host bytes (the bug this test exists to catch), cage
            // A's byte would have become 0 the moment cage B wrote to it.
            let observed = unsafe { *(sys_a as *const u8) };
            assert_eq!(
                observed, 0x5a,
                "cage A's byte must survive cage B's own reservation and write"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn arena_mapping_is_private_readwrite_nonexecutable() {
        use sysdefs::constants::fs_const::PROT_EXEC;

        let cageid = 112;
        let _cage = TestCage::new(cageid);
        with_capacity(64, || {
            let addr = reserve_destination(cageid, 8, 1).expect("reservation");
            let cage = get_cage(cageid).expect("test cage still exists");
            let vmmap = cage.vmmap.read();
            let entry = vmmap
                .find_page(addr >> PAGESHIFT)
                .expect("vmmap entry for the reserved page");

            assert_eq!(entry.prot, PROT_READ | PROT_WRITE);
            assert_eq!(
                entry.prot & PROT_EXEC,
                0,
                "arena pages must not be executable"
            );
            assert_eq!(entry.backing, MemoryBackingType::Anonymous);
            assert_ne!(
                entry.flags & MAP_PRIVATE as i32,
                0,
                "arena mapping must be private, not shared"
            );
        });
    }
}
