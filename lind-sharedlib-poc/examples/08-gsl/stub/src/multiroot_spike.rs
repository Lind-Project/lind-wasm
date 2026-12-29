// Phase 7 SPIKE (HAND-WRITTEN, not emitter-generated) — gsl_multiroot_fsolver with a
// gsl_vector-valued callback, via COPY-IN/OUT.
//
// NOT borrow-token: handing the app a borrowed handle token would make its gsl_vector_get/set
// re-enter the sandbox DURING the callback, but the callback fires while the outer
// gsl_multiroot_fsolver_iterate call already holds `LIB.lock()` (stub lib.rs) — a second
// lock() deadlocks (std::Mutex is non-reentrant). See PHASE7-9_DESIGN.md.
//
// COPY-IN/OUT avoids the lock entirely: the upcall handler pulls the guest input vector `x`
// out of guest memory (UpcallCtx.read_bytes), runs the app's native callback against HOST-side
// buffers (its gsl_vector_get/set are served from BORROWED below — no sandbox call), then
// writes the app's output vector `f` back into guest memory (write_bytes).
//
// The one spike hack: vector_generated.rs's gsl_vector_get/set gained a BORROWED fast-path.
// The production version moves that into a new emitter "vhandle" carrier (PHASE7-9_DESIGN.md).

const CLASS_MULTIROOT_FSOLVER: u32 = 49;
const MULTIROOT_FN_SLOT: i32 = 783;

// Host-borrowed vectors live only for the duration of one callback: sentinel (== the host
// *f64 of a copied buffer) -> element count. gsl_vector_get/set check this BEFORE the sandbox
// path, so the app's element access hits host memory and never re-enters the (locked) sandbox.
thread_local! {
    static BORROWED: core::cell::RefCell<HashMap<usize, usize>> =
        core::cell::RefCell::new(HashMap::new());
}

/// True if `v` is a currently-borrowed host vector (used by gsl_vector_get/set).
pub(crate) fn borrowed_contains(v: usize) -> bool {
    BORROWED.with(|b| b.borrow().contains_key(&v))
}

// Stored carrier: solver token -> (app f ptr, app params ptr, n). Replayed around iterate.
static MULTIROOT_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize, usize)>>> = OnceLock::new();
fn multiroot_fns() -> &'static Mutex<HashMap<u64, (usize, usize, usize)>> {
    MULTIROOT_FNS.get_or_init(|| Mutex::new(HashMap::new()))
}

// The (f, params, n) active for the in-flight set/iterate (pushed around the sandbox call so
// the upcall handler knows which native callback to run). A stack to be re-entrancy-safe.
thread_local! {
    static ACTIVE_MULTIROOT: core::cell::RefCell<Vec<(usize, usize, usize)>> =
        core::cell::RefCell::new(Vec::new());
}
struct MultirootGuard;
impl MultirootGuard {
    fn from_parts(fp: usize, pp: usize, n: usize) -> Self {
        ACTIVE_MULTIROOT.with(|s| s.borrow_mut().push((fp, pp, n)));
        MultirootGuard
    }
}
impl Drop for MultirootGuard {
    fn drop(&mut self) { ACTIVE_MULTIROOT.with(|s| { s.borrow_mut().pop(); }); }
}

#[inline]
fn u32le(b: &[u8]) -> u32 { u32::from_le_bytes(b.try_into().unwrap()) }

/// slot 783: multiroot f(x, params, f). a = [guest x*, guest f*, n]. COPY-IN/OUT.
/// The guest gsl_vector layout on wasm32 is { size@0, stride@4, data@8 } (4-byte fields);
/// element i is a little-endian f64 at `data + i*stride*8`.
fn multiroot_f_upcall(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {
    let (xv, fv, n) = (a[0], a[1], a[2] as usize);
    // Read the x and f gsl_vector headers (stride + data offset).
    let xh = match ctx.read_bytes(xv, 12) { Some(b) if b.len() == 12 => b, _ => return -1 };
    let (x_stride, x_data) = (u32le(&xh[4..8]) as i32, u32le(&xh[8..12]) as i32);
    let fh = match ctx.read_bytes(fv, 12) { Some(b) if b.len() == 12 => b, _ => return -1 };
    let (f_stride, f_data) = (u32le(&fh[4..8]) as i32, u32le(&fh[8..12]) as i32);

    // Copy x IN to a host buffer.
    let mut xbuf = vec![0f64; n];
    for i in 0..n {
        let off = x_data + (i as i32) * x_stride * 8;
        match ctx.read_bytes(off, 8) {
            Some(b) if b.len() == 8 => xbuf[i] = f64::from_le_bytes(b.try_into().unwrap()),
            _ => return -1,
        }
    }
    let mut fbuf = vec![0f64; n];
    let (x_sent, f_sent) = (xbuf.as_mut_ptr() as usize, fbuf.as_mut_ptr() as usize);
    BORROWED.with(|b| { let mut m = b.borrow_mut(); m.insert(x_sent, n); m.insert(f_sent, n); });

    let (fp, pp, _n) = ACTIVE_MULTIROOT.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0)));
    let status = if fp != 0 {
        // SAFETY: fp is the app's native callback; C ABI int(const gsl_vector*, void*, gsl_vector*).
        // x_sent / f_sent are opaque to the app (GSL apps touch vectors only via get/set).
        let f: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int =
            unsafe { core::mem::transmute(fp) };
        f(x_sent as *const c_void, pp as *mut c_void, f_sent as *mut c_void)
    } else { -1 };

    // Copy f OUT back into the guest output vector.
    for i in 0..n {
        let off = f_data + (i as i32) * f_stride * 8;
        ctx.write_bytes(off, &fbuf[i].to_le_bytes());
    }
    BORROWED.with(|b| { let mut m = b.borrow_mut(); m.remove(&x_sent); m.remove(&f_sent); });
    status as i32
}

/// Wire slot 783. Call from lib()'s init, after register_callback_upcalls().
pub fn register_multiroot_spike_upcall() {
    register_upcall(MULTIROOT_FN_SLOT, Box::new(multiroot_f_upcall));
}

// library-owned type descriptors — value is the index resolved in the shim's table.
#[unsafe(no_mangle)] pub static gsl_multiroot_fsolver_dnewton: usize = 1;
#[unsafe(no_mangle)] pub static gsl_multiroot_fsolver_broyden: usize = 2;
#[unsafe(no_mangle)] pub static gsl_multiroot_fsolver_hybrid: usize = 3;
#[unsafe(no_mangle)] pub static gsl_multiroot_fsolver_hybrids: usize = 4;

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fsolver_alloc(t: *const c_void, n: usize) -> *mut c_void {
    call_handle("lind_gsl_multiroot_fsolver_alloc",
        &mut [Arg::I32(t as usize as i64 as i32), Arg::USize(n)], CLASS_MULTIROOT_FSOLVER) as *mut c_void
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fsolver_set(s: *mut c_void, f: *const c_void, x: *mut c_void) -> c_int {
    // `f` is the APP's gsl_multiroot_function — a HOST (64-bit) struct { f@0, n@8, params@16 }.
    let base = f as *const usize;
    let (fp, n, pp) = unsafe { (*base.add(0), *base.add(1), *base.add(2)) };
    multiroot_fns().lock().unwrap().insert(s as u64, (fp, pp, n));
    // set triggers an initial callback inside the sandbox — cover it with the guard.
    let _g = MultirootGuard::from_parts(fp, pp, n);
    let _r = call("lind_gsl_multiroot_fsolver_set", &mut [
        Arg::Handle { class: CLASS_MULTIROOT_FSOLVER, token: s as u64, release: false },
        Arg::USize(n),
        Arg::Handle { class: CLASS_VECTOR, token: x as u64, release: false },
    ]);
    _r as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fsolver_iterate(s: *mut c_void) -> c_int {
    let (fp, pp, n) = multiroot_fns().lock().unwrap().get(&(s as u64)).copied().unwrap_or((0, 0, 0));
    let _g = MultirootGuard::from_parts(fp, pp, n);
    let _r = call("lind_gsl_multiroot_fsolver_iterate",
        &mut [Arg::Handle { class: CLASS_MULTIROOT_FSOLVER, token: s as u64, release: false }]);
    _r as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fsolver_root(s: *mut c_void) -> *mut c_void {
    // Returns the solver's internal x vector as a fresh CLASS_VECTOR token; the app reads it
    // OUTSIDE the callback (normal sandbox path, no deadlock).
    call_handle("lind_gsl_multiroot_fsolver_root",
        &mut [Arg::Handle { class: CLASS_MULTIROOT_FSOLVER, token: s as u64, release: false }], CLASS_VECTOR) as *mut c_void
}

#[unsafe(no_mangle)]
pub extern "C" fn gsl_multiroot_fsolver_free(s: *mut c_void) {
    multiroot_fns().lock().unwrap().remove(&(s as u64));
    let _ = call("lind_gsl_multiroot_fsolver_free",
        &mut [Arg::Handle { class: CLASS_MULTIROOT_FSOLVER, token: s as u64, release: true }]);
}
