#[cfg(not(target_arch = "x86_64"))]
compile_error!("make_syscall_rdtsc requires x86_64");

use cage::{add_cage, with_cage, Cage};
use std::arch::x86_64::{_mm_lfence, _rdtsc};
use std::hint::black_box;
use std::sync::atomic::{compiler_fence, Ordering};
use sysdefs::constants::lind_platform_const::RUNTIME_TYPE_WASMTIME;
use threei::handler_table::register_handler_impl;
use threei::{make_syscall, register_trampoline, set_cage_runtime};

const CALLER: u64 = 1;
const GRATE: u64 = 2;
const TARGET: u64 = 3;
const SYSCALL: u64 = 102;
const GRATE_FUNCTION: u64 = 0x1234;
const WARMUP: usize = 100_000;
const BATCHES: usize = 101;
const CALLS_PER_BATCH: usize = 100_000;

#[inline(never)]
extern "C" fn zero_trampoline(
    _function: u64,
    _grate: u64,
    _arg1: u64,
    _arg1_cage: u64,
    _arg2: u64,
    _arg2_cage: u64,
    _arg3: u64,
    _arg3_cage: u64,
    _arg4: u64,
    _arg4_cage: u64,
    _arg5: u64,
    _arg5_cage: u64,
    _arg6: u64,
    _arg6_cage: u64,
) -> i64 {
    0
}

extern "C" fn probe_trampoline(
    function: u64,
    grate: u64,
    arg1: u64,
    arg1_cage: u64,
    arg2: u64,
    arg2_cage: u64,
    arg3: u64,
    arg3_cage: u64,
    arg4: u64,
    arg4_cage: u64,
    arg5: u64,
    arg5_cage: u64,
    arg6: u64,
    arg6_cage: u64,
) -> i64 {
    i64::from(
        [
            function, grate, arg1, arg1_cage, arg2, arg2_cage, arg3, arg3_cage, arg4, arg4_cage,
            arg5, arg5_cage, arg6, arg6_cage,
        ] == [
            GRATE_FUNCTION,
            GRATE,
            1,
            CALLER,
            2,
            CALLER,
            3,
            CALLER,
            4,
            CALLER,
            5,
            CALLER,
            6,
            CALLER,
        ],
    )
}

#[inline(always)]
fn dispatch() -> i64 {
    make_syscall(
        black_box(CALLER),
        black_box(SYSCALL),
        0,
        black_box(TARGET),
        1,
        CALLER,
        2,
        CALLER,
        3,
        CALLER,
        4,
        CALLER,
        5,
        CALLER,
        6,
        CALLER,
    )
}

#[inline(always)]
fn timestamp() -> u64 {
    compiler_fence(Ordering::SeqCst);
    // LFENCE orders execution on both sides of RDTSC on this Intel benchmark host.
    let ticks = unsafe {
        _mm_lfence();
        let ticks = _rdtsc();
        _mm_lfence();
        ticks
    };
    compiler_fence(Ordering::SeqCst);
    ticks
}

fn main() {
    for id in [CALLER, GRATE, TARGET] {
        add_cage(id, Cage::new(id, CALLER, "/".into(), RUNTIME_TYPE_WASMTIME));
    }
    set_cage_runtime(GRATE, RUNTIME_TYPE_WASMTIME);
    assert_eq!(
        register_handler_impl(CALLER, SYSCALL, GRATE, GRATE_FUNCTION),
        0
    );

    register_trampoline(RUNTIME_TYPE_WASMTIME, probe_trampoline, 0);
    assert_eq!(dispatch(), 1, "grate dispatch/argument preflight failed");
    with_cage(TARGET, |cage| cage.is_dead.store(true, Ordering::Release)).unwrap();
    assert_eq!(
        dispatch(),
        -(sysdefs::constants::err_const::Errno::ESRCH as i64),
        "cross-cage dispatch did not reject a dead target"
    );
    with_cage(TARGET, |cage| cage.is_dead.store(false, Ordering::Release)).unwrap();
    assert_eq!(dispatch(), 1, "live target did not reach the trampoline");
    register_trampoline(RUNTIME_TYPE_WASMTIME, zero_trampoline, 0);
    assert_eq!(dispatch(), 0);

    for _ in 0..WARMUP {
        assert_eq!(black_box(dispatch()), 0);
    }

    let mut timer_ticks = Vec::with_capacity(1001);
    for _ in 0..1001 {
        let start = timestamp();
        timer_ticks.push(timestamp() - start);
    }
    timer_ticks.sort_unstable();

    let mut samples = Vec::with_capacity(BATCHES);
    for _ in 0..BATCHES {
        let mut results = 0;
        let start = timestamp();
        for _ in 0..CALLS_PER_BATCH {
            results |= black_box(dispatch());
        }
        let elapsed = timestamp() - start;
        assert_eq!(results, 0, "a measured dispatch returned nonzero");
        samples.push(elapsed);
    }
    assert_eq!(
        with_cage(GRATE, |cage| cage.grate_inflight.load(Ordering::Acquire)),
        Some(0),
        "dispatch leaked an in-flight reference"
    );

    println!(
        "backend={}",
        if cfg!(feature = "hashmap") {
            "hashmap"
        } else {
            "dashmap"
        }
    );
    println!("caller={CALLER} target={TARGET} grate={GRATE} cross_cage_liveness_check=true");
    println!("warmup={WARMUP} batches={BATCHES} calls_per_batch={CALLS_PER_BATCH}");
    println!(
        "timer_ticks_min={} timer_ticks_median={}",
        timer_ticks[0], timer_ticks[500]
    );
    println!("batch,total_tsc_ticks,tsc_ticks_per_call");
    for (batch, ticks) in samples.iter().enumerate() {
        println!(
            "{batch},{ticks},{:.4}",
            *ticks as f64 / CALLS_PER_BATCH as f64
        );
    }
    samples.sort_unstable();
    let per_call = |ticks: u64| ticks as f64 / CALLS_PER_BATCH as f64;
    println!(
        "summary_tsc_ticks_per_call min={:.4} median={:.4} p95={:.4} max={:.4} mean={:.4}",
        per_call(samples[0]),
        per_call(samples[BATCHES / 2]),
        per_call(samples[(BATCHES - 1) * 95 / 100]),
        per_call(samples[BATCHES - 1]),
        per_call(samples.iter().sum::<u64>()) / BATCHES as f64,
    );
}
