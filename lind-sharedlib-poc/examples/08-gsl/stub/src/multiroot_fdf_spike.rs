// Phase 7 SPIKE #2 (HAND-WRITTEN) — gsl_multiroot_fdfsolver: the callback carrier has THREE
// callbacks f/df/fdf where df/fdf write a gsl_matrix Jacobian. This spikes the one piece the
// vector copy-out (multiroot-f) did not exercise: a 2-D gsl_matrix COPY-OUT + a gsl_matrix_get/set
// host-fallback. Same copy-in/out principle (no sandbox re-entry during the callback), extended to
// matrices. Once green, this folds into the emitter's vhandle carrier as handler_shape multiroot_fdf.

const CLASS_MULTIROOT_FDFSOLVER: u32 = 50;
const MRFDF_F_SLOT: i32 = 784;
const MRFDF_DF_SLOT: i32 = 785;
const MRFDF_FDF_SLOT: i32 = 786;

// Borrowed host MATRICES for one callback: sentinel (== host *f64 of a row-major buffer) -> columns.
// gsl_matrix_get/set consult this (element [i][j] at sentinel + i*cols + j). Vectors use the
// CALLBACK_BORROWED map in callbacks_generated.rs; matrices need the column count to index, so a
// separate map. (In the emitter this becomes part of the vhandle matrix infra.)
thread_local! {
    static BORROWED_MAT: core::cell::RefCell<HashMap<usize, usize>> =
        core::cell::RefCell::new(HashMap::new());
}
/// Columns of a currently-borrowed host matrix, or None (used by gsl_matrix_get/set).
pub(crate) fn borrowed_mat_cols(m: usize) -> Option<usize> {
    BORROWED_MAT.with(|b| b.borrow().get(&m).copied())
}

// Stored carrier: solver token -> (f, df, fdf, params, n). Replayed around set/iterate.
static MRFDF_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize, usize, usize, usize)>>> = OnceLock::new();
fn mrfdf_fns() -> &'static Mutex<HashMap<u64, (usize, usize, usize, usize, usize)>> {
    MRFDF_FNS.get_or_init(|| Mutex::new(HashMap::new()))
}
thread_local! {
    static ACTIVE_MRFDF: core::cell::RefCell<Vec<(usize, usize, usize, usize, usize)>> =
        const { core::cell::RefCell::new(Vec::new()) };
}
struct MrfdfGuard;
impl MrfdfGuard {
    fn from_parts(f: usize, df: usize, fdf: usize, pp: usize, n: usize) -> Self {
        ACTIVE_MRFDF.with(|s| s.borrow_mut().push((f, df, fdf, pp, n)));
        MrfdfGuard
    }
}
impl Drop for MrfdfGuard {
    fn drop(&mut self) { ACTIVE_MRFDF.with(|s| { s.borrow_mut().pop(); }); }
}

#[inline] fn mrfdf_u32le(b: &[u8]) -> u32 { u32::from_le_bytes(b.try_into().unwrap()) }
// (stride, data) of a guest gsl_vector header at p (wasm32: size@0,stride@4,data@8).
fn mrfdf_vec_hdr(ctx: &UpcallCtx, p: i32) -> Option<(i32, i32)> {
    let h = ctx.read_bytes(p, 12)?; if h.len() != 12 { return None; }
    Some((mrfdf_u32le(&h[4..8]) as i32, mrfdf_u32le(&h[8..12]) as i32))
}
// (tda, data) of a guest gsl_matrix header at p (wasm32: size1@0,size2@4,tda@8,data@12).
fn mrfdf_mat_hdr(ctx: &UpcallCtx, p: i32) -> Option<(i32, i32)> {
    let h = ctx.read_bytes(p, 16)?; if h.len() != 16 { return None; }
    Some((mrfdf_u32le(&h[8..12]) as i32, mrfdf_u32le(&h[12..16]) as i32))
}
// Copy n elements of a guest gsl_vector at `p` into a host buffer.
fn mrfdf_read_vec(ctx: &UpcallCtx, p: i32, n: usize) -> Option<Vec<f64>> {
    let (stride, data) = mrfdf_vec_hdr(ctx, p)?;
    let mut v = vec![0f64; n];
    for i in 0..n {
        let b = ctx.read_bytes(data + (i as i32) * stride * 8, 8)?;
        if b.len() != 8 { return None; }
        v[i] = f64::from_le_bytes(b.try_into().unwrap());
    }
    Some(v)
}
// Write a host buffer back into a guest gsl_vector at `p`.
fn mrfdf_write_vec(ctx: &UpcallCtx, p: i32, buf: &[f64]) {
    if let Some((stride, data)) = mrfdf_vec_hdr(ctx, p) {
        for (i, x) in buf.iter().enumerate() {
            ctx.write_bytes(data + (i as i32) * stride * 8, &x.to_le_bytes());
        }
    }
}
// Write a row-major n*n host buffer back into a guest gsl_matrix at `p`.
fn mrfdf_write_mat(ctx: &UpcallCtx, p: i32, buf: &[f64], n: usize) {
    if let Some((tda, data)) = mrfdf_mat_hdr(ctx, p) {
        for i in 0..n {
            for j in 0..n {
                let off = data + ((i as i32) * tda + j as i32) * 8;
                ctx.write_bytes(off, &buf[i * n + j].to_le_bytes());
            }
        }
    }
}

// slot 784: f(x, params, f_vec) — vector residual (proven copy-out).
fn mrfdf_f_upcall(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {
    let (xv, fv) = (a[0], a[1]);
    let (f, _df, _fdf, pp, n) = ACTIVE_MRFDF.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match mrfdf_read_vec(ctx, xv, n) { Some(v) => v, None => return -1 };
    let mut fbuf = vec![0f64; n];
    let (xs, fs) = (xbuf.as_ptr() as usize, fbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| { let mut m = b.borrow_mut(); m.insert(xs, n); m.insert(fs, n); });
    let st = if f != 0 {
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int = unsafe { core::mem::transmute(f) };
        g(xs as *const c_void, pp as *mut c_void, fs as *mut c_void)
    } else { -1 };
    mrfdf_write_vec(ctx, fv, &fbuf);
    CALLBACK_BORROWED.with(|b| { let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&fs); });
    st as i32
}

// slot 785: df(x, params, J) — Jacobian MATRIX copy-out (the new bit).
fn mrfdf_df_upcall(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {
    let (xv, jv) = (a[0], a[1]);
    let (_f, df, _fdf, pp, n) = ACTIVE_MRFDF.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match mrfdf_read_vec(ctx, xv, n) { Some(v) => v, None => return -1 };
    let mut jbuf = vec![0f64; n * n];
    let (xs, js) = (xbuf.as_ptr() as usize, jbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| { b.borrow_mut().insert(xs, n); });
    BORROWED_MAT.with(|b| { b.borrow_mut().insert(js, n); });
    let st = if df != 0 {
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int = unsafe { core::mem::transmute(df) };
        g(xs as *const c_void, pp as *mut c_void, js as *mut c_void)
    } else { -1 };
    mrfdf_write_mat(ctx, jv, &jbuf, n);
    CALLBACK_BORROWED.with(|b| { b.borrow_mut().remove(&xs); });
    BORROWED_MAT.with(|b| { b.borrow_mut().remove(&js); });
    st as i32
}

// slot 786: fdf(x, params, f_vec, J) — both at once.
fn mrfdf_fdf_upcall(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {
    let (xv, fv, jv) = (a[0], a[1], a[2]);
    let (_f, _df, fdf, pp, n) = ACTIVE_MRFDF.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match mrfdf_read_vec(ctx, xv, n) { Some(v) => v, None => return -1 };
    let mut fbuf = vec![0f64; n];
    let mut jbuf = vec![0f64; n * n];
    let (xs, fs, js) = (xbuf.as_ptr() as usize, fbuf.as_mut_ptr() as usize, jbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| { let mut m = b.borrow_mut(); m.insert(xs, n); m.insert(fs, n); });
    BORROWED_MAT.with(|b| { b.borrow_mut().insert(js, n); });
    let st = if fdf != 0 {
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void, *mut c_void) -> c_int =
            unsafe { core::mem::transmute(fdf) };
        g(xs as *const c_void, pp as *mut c_void, fs as *mut c_void, js as *mut c_void)
    } else { -1 };
    mrfdf_write_vec(ctx, fv, &fbuf);
    mrfdf_write_mat(ctx, jv, &jbuf, n);
    CALLBACK_BORROWED.with(|b| { let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&fs); });
    BORROWED_MAT.with(|b| { b.borrow_mut().remove(&js); });
    st as i32
}

pub fn register_multiroot_fdf_spike_upcalls() {
    register_upcall(MRFDF_F_SLOT, Box::new(mrfdf_f_upcall));
    register_upcall(MRFDF_DF_SLOT, Box::new(mrfdf_df_upcall));
    register_upcall(MRFDF_FDF_SLOT, Box::new(mrfdf_fdf_upcall));
}

// library-owned type descriptors.
#[unsafe(no_mangle)] pub static gsl_multiroot_fdfsolver_hybridsj: usize = 1;
#[unsafe(no_mangle)] pub static gsl_multiroot_fdfsolver_hybridj: usize = 2;
#[unsafe(no_mangle)] pub static gsl_multiroot_fdfsolver_newton: usize = 3;
#[unsafe(no_mangle)] pub static gsl_multiroot_fdfsolver_gnewton: usize = 4;

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fdfsolver_alloc(t: *const c_void, n: usize) -> *mut c_void {
    call_handle("lind_gsl_multiroot_fdfsolver_alloc",
        &mut [Arg::I32(t as usize as i64 as i32), Arg::USize(n)], CLASS_MULTIROOT_FDFSOLVER) as *mut c_void
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fdfsolver_set(s: *mut c_void, fdf: *const c_void, x: *mut c_void) -> c_int {
    // fdf is the APP's gsl_multiroot_function_fdf — HOST struct { f@0, df@8, fdf@16, n@24, params@32 }.
    let base = fdf as *const usize;
    let (ff, df, ffdf, n, pp) = unsafe { (*base.add(0), *base.add(1), *base.add(2), *base.add(3), *base.add(4)) };
    mrfdf_fns().lock().unwrap().insert(s as u64, (ff, df, ffdf, pp, n));
    let _g = MrfdfGuard::from_parts(ff, df, ffdf, pp, n);
    let _r = call("lind_gsl_multiroot_fdfsolver_set", &mut [
        Arg::Handle { class: CLASS_MULTIROOT_FDFSOLVER, token: s as u64, release: false },
        Arg::USize(n),
        Arg::Handle { class: CLASS_VECTOR, token: x as u64, release: false },
    ]);
    _r as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fdfsolver_iterate(s: *mut c_void) -> c_int {
    let (ff, df, ffdf, pp, n) = mrfdf_fns().lock().unwrap().get(&(s as u64)).copied().unwrap_or((0, 0, 0, 0, 0));
    let _g = MrfdfGuard::from_parts(ff, df, ffdf, pp, n);
    let _r = call("lind_gsl_multiroot_fdfsolver_iterate",
        &mut [Arg::Handle { class: CLASS_MULTIROOT_FDFSOLVER, token: s as u64, release: false }]);
    _r as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fdfsolver_root(s: *mut c_void) -> *mut c_void {
    call_handle("lind_gsl_multiroot_fdfsolver_root",
        &mut [Arg::Handle { class: CLASS_MULTIROOT_FDFSOLVER, token: s as u64, release: false }], CLASS_VECTOR) as *mut c_void
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fdfsolver_free(s: *mut c_void) {
    mrfdf_fns().lock().unwrap().remove(&(s as u64));
    let _ = call("lind_gsl_multiroot_fdfsolver_free",
        &mut [Arg::Handle { class: CLASS_MULTIROOT_FDFSOLVER, token: s as u64, release: true }]);
}
