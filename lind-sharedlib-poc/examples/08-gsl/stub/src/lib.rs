// GSL stub — the native .so whose exported gsl_* symbols run their real implementations
// inside the lind sandbox. The test suite / app links this like normal GSL (-lgsl) and
// calls these symbols unaware the work happens in a wasm guest. First call brings up the
// runtime and instantiates the GSL guest; later calls reuse it.
//
// First targets: gsl_poly_solve_quadratic / gsl_poly_solve_cubic — scalars in, out-pointers,
// int return. (gsl_poly_eval is INLINE in GSL's headers, so it compiles into the caller and
// can't be sandboxed — nothing to forward.)

use std::collections::HashMap; // shared by the include!-d solvers.rs / ode.rs / qrng.rs
use std::sync::{Mutex, OnceLock};

use core::ffi::{
    c_char, c_uchar, c_short, c_ushort, c_int, c_uint, c_long, c_ulong,
    c_longlong, c_ulonglong, c_void,
};

use lind_boot::{Arg, CliOptions, OutLen, SandboxedLib, UpcallCtx, init_sandboxed_lib, register_upcall};

// ---------------------------------------------------------------------------
// Test-harness shims. Nearly every GSL <mod>/test.c calls these in main() before any
// real work (gsl_ieee_env_setup = FPU rounding/error mode, the error-handler plumbing,
// gsl_strerror). They touch no library data, so HOST-side no-ops satisfy the linker and
// let a module's REAL test run; numeric assertions (gsl_test_rel on computed values) are
// unaffected. Error-injection assertions that depend on a custom handler firing may not
// pass — acceptable for a first coverage number. These do NOT enter the sandbox.
// ---------------------------------------------------------------------------
#[unsafe(no_mangle)] pub extern "C" fn gsl_ieee_env_setup() {}
#[unsafe(no_mangle)] pub extern "C" fn gsl_set_error_handler(_h: *mut c_void) -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn gsl_set_error_handler_off() -> *mut c_void { core::ptr::null_mut() }
#[unsafe(no_mangle)] pub extern "C" fn gsl_strerror(_errno: c_int) -> *const c_char {
    b"gsl error (sandboxed)\0".as_ptr() as *const c_char
}
// gsl_error is the reporter behind the GSL_ERROR macros. The real one invokes the
// installed handler (default: abort). We run with the handler off, so a host-side
// no-op matches that contract: control returns to the caller, which then propagates
// the error code via its normal return path. Infra glue, not a marshalled call.
#[unsafe(no_mangle)] pub extern "C" fn gsl_error(
    _reason: *const c_char, _file: *const c_char, _line: c_int, _gsl_errno: c_int) {}

static LIB: OnceLock<Mutex<SandboxedLib>> = OnceLock::new();

fn module_path() -> String {
    std::env::var("LIND_MODULE").unwrap_or_else(|_| "gsl_lind_shim.cwasm".to_string())
}

// Stage E callback state: the ODE right-hand-side (func addr, params addr) currently being
// integrated. Stage B's ACTIVE_FN + gsl_function_upcall + slot-777 registration now live in
// the generated integration_generated.rs (shared with the 1-D solvers); ODE stays here.
thread_local! {
    static ACTIVE_ODE: core::cell::RefCell<Vec<(usize, usize)>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// slot 778: the ODE right-hand side. The guest trampoline packs `[t | y[0..dim)]` at a[0] and
/// passes dim in a[1]; we read t and y, run the app's RHS NATIVELY to fill a dydt vector, and
/// write it back into the scratch's second half. Returns the RHS status to the guest.
fn ode_func_upcall(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {
    let addr = a[0];
    let dim = a[1] as usize;
    let total = ((1 + 2 * dim) * 8) as i32;
    let bytes = match ctx.read_bytes(addr, total) {
        Some(b) if b.len() == total as usize => b,
        _ => return -1,
    };
    let t = f64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let mut y = vec![0f64; dim];
    for i in 0..dim {
        y[i] = f64::from_le_bytes(bytes[8 + 8 * i..16 + 8 * i].try_into().unwrap());
    }
    let (fp, pp) = ACTIVE_ODE.with(|s| s.borrow().last().copied().unwrap_or((0, 0)));
    if fp == 0 {
        return -1;
    }
    let mut dydt = vec![0f64; dim];
    // SAFETY: fp is the app's RHS; C ABI int(double, const double*, double*, void*).
    let f: extern "C" fn(f64, *const f64, *mut f64, *mut c_void) -> c_int = unsafe { core::mem::transmute(fp) };
    let status = f(t, y.as_ptr(), dydt.as_mut_ptr(), pp as *mut c_void);
    let mut out = Vec::with_capacity(dim * 8);
    for v in &dydt {
        out.extend_from_slice(&v.to_le_bytes());
    }
    ctx.write_bytes(addr + ((1 + dim) * 8) as i32, &out); // write dydt into the scratch's 2nd half
    status as i32
}

fn lib() -> &'static Mutex<SandboxedLib> {
    LIB.get_or_init(|| {
        // Register the guest->host callbacks BEFORE init — the runtime consults the global
        // upcall registry whenever the guest calls __lind_upcall(slot, ...).
        register_callback_upcalls();                     // Stage B: gsl_function slot 777 (generated)
        register_upcall(778, Box::new(ode_func_upcall)); // Stage E: ODE RHS
        let cli = CliOptions::for_sandboxed_lib(module_path());
        let sandboxed_lib = init_sandboxed_lib(cli)
            .unwrap_or_else(|e| panic!("lind sandboxed-lib init failed: {e:?}"));
        Mutex::new(sandboxed_lib)
    })
}

/// Print `[sandbox] <name>` to stderr when LIND_TRACE is set — a per-call audit trail
/// proving the symbol ran through the guest (not the native fallback).
fn trace(name: &str) {
    if std::env::var_os("LIND_TRACE").is_some() {
        eprintln!("[sandbox] {name}");
    }
}

/// Call a guest export; returns the guest's integer return value.
fn call(name: &str, args: &mut [Arg]) -> i64 {
    trace(name);
    lib()
        .lock()
        .unwrap()
        .call(name, args)
        .unwrap_or_else(|e| panic!("lind call `{name}` failed: {e:?}"))
}

/// Call a guest export that returns `double` (used by the generated statistics wrappers).
fn call_f64(name: &str, args: &mut [Arg]) -> f64 {
    trace(name);
    lib()
        .lock()
        .unwrap()
        .call_f64(name, args)
        .unwrap_or_else(|e| panic!("lind call `{name}` failed: {e:?}"))
}

/// Call a guest export that returns `float` (used by the generated `_float` handle modules).
fn call_f32(name: &str, args: &mut [Arg]) -> f32 {
    trace(name);
    lib()
        .lock()
        .unwrap()
        .call_f32(name, args)
        .unwrap_or_else(|e| panic!("lind call `{name}` failed: {e:?}"))
}

/// Call a guest **constructor** that returns a pointer to an opaque object; register the
/// returned guest offset as a handle of `class` and hand the caller the opaque token.
fn call_handle(name: &str, args: &mut [Arg], class: u32) -> u64 {
    trace(name);
    lib()
        .lock()
        .unwrap()
        .call_handle(name, args, class)
        .unwrap_or_else(|e| panic!("lind call `{name}` failed: {e:?}"))
}

// ---------------------------------------------------------------------------
// gsl_sort_vector — kept hand-written: it belongs to the SORT module, not the vector
// module. The gsl_vector object itself is now owned by the GENERATED vector module
// (see gen_gsl_handle.py), which defines the CLASS_VECTOR constant used here. The opaque
// handle still only works while the app reaches the vector through wrapped FUNCTIONS
// (gsl_vector_get/set are inline under HAVE_INLINE — the app must be built without it).
// ---------------------------------------------------------------------------
#[unsafe(no_mangle)]
pub extern "C" fn gsl_sort_vector(v: *mut c_void) {
    call(
        "lind_gsl_sort_vector",
        &mut [Arg::Handle { class: CLASS_VECTOR, token: v as u64, release: false }],
    );
}

/// Write an out-double back to a caller pointer (if non-null). The roots are only written by
/// GSL when they exist; for the no-real-root case the caller ignores them, so a copy-back of
/// whatever the guest left is harmless.
unsafe fn put(p: *mut f64, bytes: [u8; 8]) {
    if !p.is_null() {
        unsafe { *p = f64::from_le_bytes(bytes) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_poly_solve_quadratic(
    a: f64, b: f64, c: f64, x0: *mut f64, x1: *mut f64,
) -> c_int {
    let mut o0 = [0u8; 8];
    let mut o1 = [0u8; 8];
    let n = call(
        "lind_gsl_poly_solve_quadratic",
        &mut [
            Arg::F64(a),
            Arg::F64(b),
            Arg::F64(c),
            Arg::Out { dst: &mut o0, len: OutLen::Cap },
            Arg::Out { dst: &mut o1, len: OutLen::Cap },
        ],
    ) as c_int;
    unsafe {
        put(x0, o0);
        put(x1, o1);
    }
    n
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_poly_solve_cubic(
    a: f64, b: f64, c: f64, x0: *mut f64, x1: *mut f64, x2: *mut f64,
) -> c_int {
    let mut o0 = [0u8; 8];
    let mut o1 = [0u8; 8];
    let mut o2 = [0u8; 8];
    let n = call(
        "lind_gsl_poly_solve_cubic",
        &mut [
            Arg::F64(a),
            Arg::F64(b),
            Arg::F64(c),
            Arg::Out { dst: &mut o0, len: OutLen::Cap },
            Arg::Out { dst: &mut o1, len: OutLen::Cap },
            Arg::Out { dst: &mut o2, len: OutLen::Cap },
        ],
    ) as c_int;
    unsafe {
        put(x0, o0);
        put(x1, o1);
        put(x2, o2);
    }
    n
}

/// gsl_poly_eval_derivs(c[lenc], lenc, x, res[lenres], lenres): evaluate the polynomial with
/// coefficients `c` and its derivatives at `x`, writing lenres results into `res`. First GSL
/// function with an input array AND an output array:
///   - `c`   -> Arg::Buf  (copy lenc doubles INTO the guest)
///   - `res` -> Arg::Out  (guest writes lenres doubles; copied straight back into the caller's
///              buffer — we view res's bytes directly as the Out dst, so no extra copy)
/// GSL fully fills res[0..lenres], so Out (not InOut) is safe.
#[unsafe(no_mangle)]
pub extern "C" fn gsl_poly_eval_derivs(
    c: *const f64, lenc: usize, x: f64, res: *mut f64, lenres: usize,
) -> c_int {
    let cb = unsafe { core::slice::from_raw_parts(c as *const u8, lenc.saturating_mul(8)) };
    let resb = unsafe { core::slice::from_raw_parts_mut(res as *mut u8, lenres.saturating_mul(8)) };
    call(
        "lind_gsl_poly_eval_derivs",
        &mut [
            Arg::Buf(cb),
            Arg::USize(lenc),
            Arg::F64(x),
            Arg::Out { dst: resb, len: OutLen::Cap },
            Arg::USize(lenres),
        ],
    ) as c_int
}

// ---------------------------------------------------------------------------
// Tier-1 tail: hand-written wrappers for the irregular flat functions the generators
// skip — polynomial divided differences, the array-valued randist pdfs, and the
// special-function `_e` forms with a second (sign) output. All use existing Arg kinds.
// ---------------------------------------------------------------------------
use core::slice::{from_raw_parts, from_raw_parts_mut};

// --- polynomial divided differences (poly/dd.c) ---
#[unsafe(no_mangle)]
pub extern "C" fn gsl_poly_dd_init(dd: *mut f64, xa: *const f64, ya: *const f64, size: usize) -> c_int {
    let dd_b = unsafe { from_raw_parts_mut(dd as *mut u8, size * 8) };
    let xa_b = unsafe { from_raw_parts(xa as *const u8, size * 8) };
    let ya_b = unsafe { from_raw_parts(ya as *const u8, size * 8) };
    call("lind_gsl_poly_dd_init", &mut [
        Arg::Out { dst: dd_b, len: OutLen::Cap }, Arg::Buf(xa_b), Arg::Buf(ya_b), Arg::USize(size),
    ]) as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_poly_dd_eval(dd: *const f64, xa: *const f64, size: usize, x: f64) -> f64 {
    let dd_b = unsafe { from_raw_parts(dd as *const u8, size * 8) };
    let xa_b = unsafe { from_raw_parts(xa as *const u8, size * 8) };
    call_f64("lind_gsl_poly_dd_eval", &mut [Arg::Buf(dd_b), Arg::Buf(xa_b), Arg::USize(size), Arg::F64(x)])
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_poly_dd_taylor(
    c: *mut f64, xp: f64, dd: *const f64, xa: *const f64, size: usize, w: *mut f64,
) -> c_int {
    let c_b = unsafe { from_raw_parts_mut(c as *mut u8, size * 8) };
    let dd_b = unsafe { from_raw_parts(dd as *const u8, size * 8) };
    let xa_b = unsafe { from_raw_parts(xa as *const u8, size * 8) };
    let w_b = unsafe { from_raw_parts_mut(w as *mut u8, size * 8) }; // scratch; copy-back harmless
    call("lind_gsl_poly_dd_taylor", &mut [
        Arg::Out { dst: c_b, len: OutLen::Cap }, Arg::F64(xp), Arg::Buf(dd_b), Arg::Buf(xa_b),
        Arg::USize(size), Arg::Out { dst: w_b, len: OutLen::Cap },
    ]) as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_poly_dd_hermite_init(
    dd: *mut f64, z: *mut f64, xa: *const f64, ya: *const f64, dya: *const f64, size: usize,
) -> c_int {
    // Hermite doubles the node set: dd and z hold 2*size entries.
    let dd_b = unsafe { from_raw_parts_mut(dd as *mut u8, 2 * size * 8) };
    let z_b = unsafe { from_raw_parts_mut(z as *mut u8, 2 * size * 8) };
    let xa_b = unsafe { from_raw_parts(xa as *const u8, size * 8) };
    let ya_b = unsafe { from_raw_parts(ya as *const u8, size * 8) };
    let dya_b = unsafe { from_raw_parts(dya as *const u8, size * 8) };
    call("lind_gsl_poly_dd_hermite_init", &mut [
        Arg::Out { dst: dd_b, len: OutLen::Cap }, Arg::Out { dst: z_b, len: OutLen::Cap },
        Arg::Buf(xa_b), Arg::Buf(ya_b), Arg::Buf(dya_b), Arg::USize(size),
    ]) as c_int
}

// --- array-valued randist pdfs: dirichlet(K doubles×2), multinomial(K doubles + K uints) ---
#[unsafe(no_mangle)]
pub extern "C" fn gsl_ran_dirichlet_pdf(k: usize, alpha: *const f64, theta: *const f64) -> f64 {
    let a = unsafe { from_raw_parts(alpha as *const u8, k * 8) };
    let t = unsafe { from_raw_parts(theta as *const u8, k * 8) };
    call_f64("lind_gsl_ran_dirichlet_pdf", &mut [Arg::USize(k), Arg::Buf(a), Arg::Buf(t)])
}
#[unsafe(no_mangle)]
pub extern "C" fn gsl_ran_dirichlet_lnpdf(k: usize, alpha: *const f64, theta: *const f64) -> f64 {
    let a = unsafe { from_raw_parts(alpha as *const u8, k * 8) };
    let t = unsafe { from_raw_parts(theta as *const u8, k * 8) };
    call_f64("lind_gsl_ran_dirichlet_lnpdf", &mut [Arg::USize(k), Arg::Buf(a), Arg::Buf(t)])
}
#[unsafe(no_mangle)]
pub extern "C" fn gsl_ran_multinomial_pdf(k: usize, p: *const f64, n: *const c_uint) -> f64 {
    let pb = unsafe { from_raw_parts(p as *const u8, k * 8) };
    let nb = unsafe { from_raw_parts(n as *const u8, k * 4) };
    call_f64("lind_gsl_ran_multinomial_pdf", &mut [Arg::USize(k), Arg::Buf(pb), Arg::Buf(nb)])
}
#[unsafe(no_mangle)]
pub extern "C" fn gsl_ran_multinomial_lnpdf(k: usize, p: *const f64, n: *const c_uint) -> f64 {
    let pb = unsafe { from_raw_parts(p as *const u8, k * 8) };
    let nb = unsafe { from_raw_parts(n as *const u8, k * 4) };
    call_f64("lind_gsl_ran_multinomial_lnpdf", &mut [Arg::USize(k), Arg::Buf(pb), Arg::Buf(nb)])
}

// --- special-function `_e` forms with a second (sign) output: result[16] + sgn[8] ---
fn call_sgn_e(name: &str, scalars: &[f64], result: *mut c_void, sgn: *mut f64) -> c_int {
    let mut r = [0u8; 16];
    let mut s = [0u8; 8];
    // Scope the args so their mutable borrows of r/s end before we read them back.
    let st = {
        let mut args: Vec<Arg> = scalars.iter().map(|&v| Arg::F64(v)).collect();
        args.push(Arg::Out { dst: &mut r, len: OutLen::Cap });
        args.push(Arg::Out { dst: &mut s, len: OutLen::Cap });
        call(name, &mut args) as c_int
    };
    if !result.is_null() {
        unsafe { core::ptr::copy_nonoverlapping(r.as_ptr(), result as *mut u8, 16) };
    }
    unsafe { put(sgn, s) };
    st
}
#[unsafe(no_mangle)]
pub extern "C" fn gsl_sf_lngamma_sgn_e(x: f64, result: *mut c_void, sgn: *mut f64) -> c_int {
    call_sgn_e("lind_gsl_sf_lngamma_sgn_e", &[x], result, sgn)
}
#[unsafe(no_mangle)]
pub extern "C" fn gsl_sf_lnpoch_sgn_e(a: f64, x: f64, result: *mut c_void, sgn: *mut f64) -> c_int {
    call_sgn_e("lind_gsl_sf_lnpoch_sgn_e", &[a, x], result, sgn)
}
#[unsafe(no_mangle)]
pub extern "C" fn gsl_sf_lnbeta_sgn_e(x: f64, y: f64, result: *mut c_void, sgn: *mut f64) -> c_int {
    call_sgn_e("lind_gsl_sf_lnbeta_sgn_e", &[x, y], result, sgn)
}

// GSL sort module — generated marshalling (see gen_gsl_sort.py).
include!("sort_generated.rs");

// GSL statistics module — generated marshalling (see gen_gsl_stats.py).
include!("stats_generated.rs");

// GSL scalar modules (cdf / randist pdf / sys) — generated marshalling (see gen_gsl_scalar.py).
include!("scalar_generated.rs");

// GSL special-function `_e` forms (gsl_sf_*_e, result-struct out) — see gen_gsl_sf_result.py.
include!("sf_result_generated.rs");

// GSL opaque-handle modules (Tier 2) — generated marshalling (see gen_gsl_handle.py).
include!("vector_generated.rs"); // defines CLASS_VECTOR, used by gsl_sort_vector above
include!("vector_float_generated.rs");
include!("vector_int_generated.rs");
include!("vector_uint_generated.rs");
include!("matrix_generated.rs");
include!("matrix_float_generated.rs");
include!("matrix_int_generated.rs");
include!("matrix_uint_generated.rs");
include!("permutation_generated.rs");
include!("combination_generated.rs");
include!("histogram_generated.rs");
include!("linalg_generated.rs"); // free functions over matrix/permutation/vector handles
include!("eigen_symm_ws_generated.rs");  // eigen workspaces (opaque handles)
include!("eigen_symmv_ws_generated.rs");
include!("eigen_generated.rs");           // free-function solvers (matrix+vector+workspace)
include!("multifit_linear_ws_generated.rs");
include!("multifit_generated.rs");        // linear least-squares (workspace + matrix/vector)
include!("rng_generated.rs");             // random-number generators (opaque handle + TYPE pointer)
include!("ran_generated.rs");             // distribution samplers over a rng handle
include!("interp_accel_generated.rs");    // interpolation accelerator (defines CLASS_INTERP_ACCEL)
include!("spline_generated.rs");          // cubic/akima/... splines (TYPE pointer + handle + accel)
include!("callbacks_generated.rs");        // shared gsl_function callback infra: ACTIVE_FN, GslFunction, gsl_function_upcall, callback_stored_fns, register_callback_upcalls (used by all callback modules below)
include!("integration_generated.rs");       // Stage B: GENERATED integration wrappers (qng/qag/qags + workspace alloc/free) — oneshot callback
include!("deriv_generated.rs");             // Phase 3b: GENERATED numerical differentiation (central/forward/backward) — oneshot callback, no handle
include!("root_fsolver_generated.rs");      // Phase 3b: GENERATED 1-D root finding — STORED callback (replaces hand solvers.rs root half)
include!("min_fminimizer_generated.rs");    // Phase 3b: GENERATED 1-D minimization — STORED callback (replaces hand solvers.rs min half)
include!("qaws_generated.rs");              // Phase 3d: GENERATED QAWS singularity integration (own qaws_table handle + shared workspace)
include!("cquad_generated.rs");             // Phase 3d: GENERATED CQUAD integration (own cquad_workspace handle; size_t* nevals out)
include!("romberg_generated.rs");           // Phase 3d: GENERATED Romberg integration (own romberg_workspace handle; size_t* neval out)
include!("cheb_generated.rs");              // Phase 3d: GENERATED Chebyshev series (own cheb_series handle; gsl_cheb_init oneshot callback)
include!("qawo_generated.rs");              // Phase 3e: GENERATED oscillatory (qawo) + Fourier (qawf); own qawo_table handle (sine/cosine enum->int)
include!("fft.rs");                         // Stage C: FFT (in-place InOut transforms + mixed-radix handles)
include!("fft_real.rs");                    // Stage C2: real/halfcomplex mixed-radix FFT (uses span_doubles from fft.rs)
include!("blas_generated.rs");             // Stage D: BLAS over the Tier-2 vector/matrix handles
include!("ode.rs");                         // Stage E: ODE (gsl_odeiv2) via vector-valued callbacks
include!("blas_float_generated.rs");       // Stage D2: single-precision BLAS over the float handles
include!("wavelet.rs");                     // Stage F: wavelet transforms (type ptr + workspace + InOut)
include!("rstat.rs");                       // Stage G: running statistics (single workspace handle)
include!("wavelet2d.rs");                   // Stage H: 2-D wavelet (reuses wavelet + matrix handles)
include!("qrng.rs");                        // Stage I: quasi-random sequences (type ptr + handle)
