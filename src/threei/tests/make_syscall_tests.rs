// We mutate global tables (HANDLERTABLE/EXITING_TABLE) in tests.
// Rust runs tests in parallel by default, which can cause cross-test interference.
// `serial_test` lets us mark those tests #[serial] so they run one at a time.
use serial_test::serial;
use sysdefs::constants::lind_platform_const::RAWPOSIX_CAGEID;
use threei::{make_syscall, threei_const};
mod common;
use common::*;
/// Helper: pick IDs that won't collide with other tests.
const CAGE_A: u64 = 11;
const GRATE_G: u64 = 99;
const SYSCALL_FOO: u64 = 34;
const OP_ADD: u64 = 1;
const OP_REMOVE: u64 = 0;
const WIDE_RETVAL: i64 = 0x1234_5678_9abc_def0;

extern "C" fn rawposix_wide_return(
    _target_cageid: u64,
    _arg1: u64,
    _arg1_cageid: u64,
    _arg2: u64,
    _arg2_cageid: u64,
    _arg3: u64,
    _arg3_cageid: u64,
    _arg4: u64,
    _arg4_cageid: u64,
    _arg5: u64,
    _arg5_cageid: u64,
    _arg6: u64,
    _arg6_cageid: u64,
) -> i64 {
    WIDE_RETVAL
}

/// Tests whether make_syscall correctly preserves 64-bit return values.
/// This does not cover the dispatch to grate path including _call_grate_func().
#[test]
#[serial]
fn rawposix_syscall_preserves_64_bit_return_value() {
    clear_globals();
    assert_eq!(
        register_simple(
            CAGE_A,
            SYSCALL_FOO,
            RAWPOSIX_CAGEID,
            rawposix_wide_return as *const () as usize as u64,
            OP_ADD,
        ),
        0
    );

    let ret = make_syscall(
        CAGE_A,
        SYSCALL_FOO,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
    );

    assert_eq!(ret, WIDE_RETVAL);
}

#[test]
#[serial]
#[should_panic(expected = "handler table for self_cageid")]
fn non_exit_syscall_falls_through_to_rawposix_path_when_not_interposed() {
    clear_globals();

    let unknown_syscall = 0xFFFF_FFFFu64;

    let rc = make_syscall(
        CAGE_A,
        unknown_syscall,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
        0,
        CAGE_A,
    );

    assert_eq!(rc, threei_const::ELINDAPIABORTED as i64);
}

extern "C" fn echo_handler<const OFFSET: i64>(
    addr: u64,
    grate: u64,
    a: u64,
    ca: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
    f: u64,
    cf: u64,
) -> i64 {
    if (grate, a, ca, f, cf) != (GRATE_G, 1, CAGE_A, 6, CAGE_A) {
        return -1;
    }
    addr as i64 + OFFSET
}

#[test]
#[serial]
fn interposed_syscall_observes_route_updates_and_grate_exit() {
    use std::sync::atomic::Ordering;
    use threei::{
        register_trampoline, remove_cage_runtime, set_cage_runtime, unregister_trampoline,
    };
    clear_globals();
    cage::add_cage(GRATE_G, cage::Cage::new(GRATE_G, GRATE_G, "/".into()));
    set_cage_runtime(GRATE_G, 42);
    register_trampoline(42, echo_handler::<0>, 0);
    register_trampoline(43, echo_handler::<2>, 0);
    assert_eq!(register_simple(CAGE_A, SYSCALL_FOO, GRATE_G, 7, OP_ADD), 0);

    let call = || {
        make_syscall(
            CAGE_A,
            SYSCALL_FOO,
            0,
            CAGE_A,
            1,
            CAGE_A,
            2,
            CAGE_A,
            3,
            CAGE_A,
            4,
            CAGE_A,
            5,
            CAGE_A,
            6,
            CAGE_A,
        )
    };
    assert_eq!(call(), 7);
    assert_eq!(call(), 7);
    std::thread::spawn(|| register_trampoline(42, echo_handler::<1>, 0))
        .join()
        .unwrap();
    assert_eq!(call(), 8);
    assert_eq!(remove_cage_runtime(GRATE_G), Some(42));
    set_cage_runtime(GRATE_G, 43);
    assert_eq!(call(), 9);
    assert_eq!(register_simple(CAGE_A, SYSCALL_FOO, GRATE_G, 20, OP_ADD), 0);
    assert_eq!(call(), 22);

    let grate = cage::get_cage(GRATE_G).unwrap();
    grate.is_dead.store(true, Ordering::Release);
    assert_eq!(call(), -(libc::ESRCH as i64));
    assert_eq!(grate.grate_inflight.load(Ordering::Acquire), 0);
    cage::remove_cage(GRATE_G);
    assert_eq!(call(), -(libc::ESRCH as i64));
    remove_cage_runtime(GRATE_G);
    unregister_trampoline(42);
    unregister_trampoline(43);
}

#[test]
#[serial]
fn exit_markers_cover_dense_and_sparse_ids() {
    use threei::EXITING_TABLE;
    clear_globals();
    let ids = [
        0,
        sysdefs::constants::lind_platform_const::MAX_CAGEID as u64 - 1,
        u64::MAX,
    ];
    for id in ids {
        assert!(EXITING_TABLE.insert(id));
        assert!(!EXITING_TABLE.insert(id));
        assert!(EXITING_TABLE.contains(&id));
    }
    let mut marked: Vec<_> = EXITING_TABLE.iter().collect();
    marked.sort_unstable();
    assert_eq!(marked, ids);
    assert_eq!(EXITING_TABLE.remove(&0), Some(0));
    assert_eq!(EXITING_TABLE.remove(&u64::MAX), Some(u64::MAX));
    EXITING_TABLE.clear();
    assert_eq!(EXITING_TABLE.iter().count(), 0);
}
