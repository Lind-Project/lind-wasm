#!/usr/bin/env python3
# Emit a GSL module's Rust stub (stub/src/<mod>_generated.rs) and C shim
# (generated/<mod>_shim.inc.c) from libgsl.marshal.json — the validated inference
# output (compare_oracle.py: 1126/1146 AGREE, 0 mismatch). Replaces the hand-written
# gen_gsl_*.py for the mechanical shapes.
#
# Supported shapes:
#   args    : handle (registry token); scalar (int/uint/long/short/float/double);
#             buffer-in (const T* / T[]), length const or from another arg;
#             scalar-out (T* single element, T in {f64,f32,i32,u32}), copied back.
#   returns : void / scalar / handle.
#   ctors   : plain alloc -> handle; type-pointer alloc (const gsl_*_type * replaced by
#             an int index into a shim descriptor table), with any trailing args.
# Unsupported (SKIPPED with a logged reason): out ARRAYS, inout, structs (StructIn/sret),
# callbacks, ptr-arrays, cstr. Coverage is printed so gaps are explicit.
#
# Usage: python3 emit_stub_shim.py <module> [libgsl.marshal.json] [emit_config.json]
import json, os, sys, re
from collections import namedtuple, Counter

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))        # lind-wasm
EX   = os.path.join(ROOT, "lind-sharedlib-poc", "examples", "08-gsl")

MOD  = sys.argv[1] if len(sys.argv) > 1 else "rng"
JSON = sys.argv[2] if len(sys.argv) > 2 else os.path.join(EX, "libgsl.marshal.json")
CFG  = sys.argv[3] if len(sys.argv) > 3 else os.path.join(HERE, "emit_config.json")

cfg = json.load(open(CFG))
records = {f["name"]: f for f in json.load(open(JSON)).get("functions", [])}
BULK  = (MOD == "--all")
INFRA = (MOD == "callbacks")     # emit the shared per-carrier callback infra, once
CLASS_IDS = dict(cfg["class_ids"])
mspec = None if (BULK or INFRA) else cfg["modules"][MOD]
HCLASS = None if (BULK or INFRA) else mspec.get("handle_class")   # optional: deriv has no handle

# Callback carriers + per-function lifetime are curated annotations (not inferable).
# The engine emits a `callback` arg marker (kind=="callback", carrier=<name>); the
# emitter reads the full spec here (slot/trampoline/handler/signature) to generate the
# shared trampoline + host upcall and the per-function wrapper. See gsl.annotations.json.
ANN = json.load(open(os.path.join(HERE, "gsl.annotations.json")))
CALLBACKS   = ANN.get("callbacks", {})
CB_LIFETIME = ANN.get("callback_lifetime", {})
CARRIERS_USED = set()   # carriers actually referenced by emitted callback wrappers

# Stored-lifetime callback families (1-D solvers): the consumer keeps the gsl_function across
# many iterate() calls. The `set` function carries the `callback` arg (inferred) + "stored"
# lifetime; iterate/free have no callback arg of their own but must push/drop the stored
# integrand, so they're named explicitly here. Flatten into per-function role lookups.
CB_STORED = ANN.get("callback_stored", {})
STORED_SET  = {}   # set func    -> (family spec, key_arg)   [scalar gsl_function carriers]
STORED_ITER = {}   # iterate func-> (family spec, key_arg)
STORED_FREE = {}   # free func   -> (family spec, key_arg)
# fdf families (carrier kind == "fdf", 3 callbacks) route through the dedicated fdf path, not the
# scalar stored path — the binding is a 4-tuple (f,df,fdf,params) and the static carrier has 3 fns.
_CALLBACKS_ANN = ANN.get("callbacks", {})
FDF_SET, FDF_ITER, FDF_FREE = {}, {}, {}
for _fam, _spec in CB_STORED.items():
    _ka = _spec.get("key_arg", 0)
    _is_fdf = _CALLBACKS_ANN.get(_spec["carrier"], {}).get("kind") == "fdf"
    _S, _I, _F = (FDF_SET, FDF_ITER, FDF_FREE) if _is_fdf else (STORED_SET, STORED_ITER, STORED_FREE)
    _S[_spec["set"]] = (_spec, _ka)
    for _it in _spec.get("iterate", []):
        _I[_it] = (_spec, _ka)
    if _spec.get("free"):
        _F[_spec["free"]] = (_spec, _ka)
STORED_STATICS = {}   # carrier -> C static carrier var name (one per module, for stored `set`)

# Vector-valued callback families (Phase 4): the carrier passes ARRAYS across the boundary
# (ODE: f(t, y[], dydt[])), and the consumer (driver) keeps it across many apply() calls. The
# app's system struct is read at `alloc` (binding fn+params+dimension to the driver token in a
# host-side map), the carrier is rebuilt ENTIRELY inside the guest around a vector trampoline,
# and the binding is pushed active (via the carrier's vector stack) around each apply/reset.
# Unlike stored (scalar) families there is no `set`/`_iterate` — the binding happens at alloc.
CB_VECTOR = ANN.get("callback_vector", {})
VECTOR_ALLOC = {}   # alloc func   -> (family spec, carrier)
VECTOR_APPLY = {}   # apply func   -> (family spec, carrier)
VECTOR_FREE  = {}   # free func    -> (family spec, carrier)
for _fam, _spec in CB_VECTOR.items():
    _car = _spec["carrier"]
    VECTOR_ALLOC[_spec["alloc"]["name"]] = (_spec, _car)
    for _ap in _spec.get("apply", {}):
        VECTOR_APPLY[_ap] = (_spec, _car)
    if _spec.get("free"):
        VECTOR_FREE[_spec["free"]] = (_spec, _car)

# Vector carriers used ONESHOT (e.g. Monte Carlo integrand): the carrier is passed to a single
# call and sampled within it, like the scalar gsl_function integrators but vector-in. No binding
# map — the stub reads (fn,params) from the passed carrier and pushes it active for that call.
CB_VECTOR_ONESHOT = ANN.get("callback_vector_oneshot", {})   # consumer func -> {carrier, dim_arg}

# VHANDLE families (Phase 7): the callback receives gsl_vector/gsl_matrix HANDLES, not raw arrays —
# int f(const gsl_vector *x, void *params, gsl_vector *f). Borrowing the guest handle as a token and
# letting the app's gsl_vector_get/set round-trip into the sandbox would DEADLOCK (the callback fires
# while the outer iterate holds LIB.lock(); std::Mutex is non-reentrant). So the host handler does
# COPY-IN/OUT: read the input vector out via UpcallCtx into a host buffer, run the app against host
# buffers (gsl_vector_get/set served from a BORROWED map — no sandbox re-entry), write the output
# back. STORED lifetime like fdf (set binds, iterate replays, free drops). Proven by the Phase 7 spike.
CB_VHANDLE = ANN.get("callback_vhandle", {})
VHANDLE_SET, VHANDLE_ITER, VHANDLE_FREE = {}, {}, {}
for _fam, _spec in CB_VHANDLE.items():
    _ka = _spec.get("key_arg", 0)
    VHANDLE_SET[_spec["set"]] = (_spec, _ka)
    for _it in _spec.get("iterate", []):
        VHANDLE_ITER[_it] = (_spec, _ka)
    if _spec.get("free"):
        VHANDLE_FREE[_spec["free"]] = (_spec, _ka)

def class_const(hc):
    return "CLASS_" + hc.replace("gsl_", "").upper()

# DWARF type string -> (Rust host type, C spelling). Clang + GCC spellings both covered.
DWARF2RUST = {
    "double": "f64", "float": "f32",
    "char": "c_char", "signed char": "c_char", "unsigned char": "c_uchar",
    "short": "c_short", "short int": "c_short",
    "unsigned short": "c_ushort", "short unsigned int": "c_ushort",
    "int": "c_int", "unsigned int": "c_uint", "unsigned": "c_uint",
    "long": "c_long", "long int": "c_long",
    "unsigned long": "c_ulong", "long unsigned int": "c_ulong",
    "long long": "c_longlong", "long long int": "c_longlong",
    "unsigned long long": "c_ulonglong", "long long unsigned int": "c_ulonglong",
}
DWARF2C = {
    "double": "double", "float": "float",
    "char": "char", "signed char": "signed char", "unsigned char": "unsigned char",
    "short": "short", "short int": "short",
    "unsigned short": "unsigned short", "short unsigned int": "unsigned short",
    "int": "int", "unsigned int": "unsigned int", "unsigned": "unsigned int",
    "long": "long", "long int": "long",
    "unsigned long": "unsigned long", "long unsigned int": "unsigned long",
    "long long": "long long", "long long int": "long long",
    "unsigned long long": "unsigned long long", "long long unsigned int": "unsigned long long",
}
SIGNED   = {"char", "signed char", "short", "short int", "int",
            "long", "long int", "long long", "long long int"}
UNSIGNED = {"unsigned char", "unsigned short", "short unsigned int",
            "unsigned int", "unsigned", "unsigned long", "long unsigned int",
            "unsigned long long", "long long unsigned int"}
# scalar element types we can copy back from an out-pointer. Byte size is the GUEST width
# (wasm32: int/long/size_t are all 4 bytes), which is what crosses; the cast widens to the
# host C type (e.g. a guest 4-byte size_t -> host c_ulong). Mirrors the hand qng neval path.
OUT_ELEM = {  # dwarf -> (guest byte size, from_le_bytes source type, cast to C type)
    "double": (8, "f64", "f64"), "float": (4, "f32", "f32"),
    "int": (4, "i32", "c_int"), "unsigned int": (4, "u32", "c_uint"), "unsigned": (4, "u32", "c_uint"),
    "long": (4, "i32", "c_long"), "long int": (4, "i32", "c_long"),
    "unsigned long": (4, "u32", "c_ulong"), "long unsigned int": (4, "u32", "c_ulong"),
}

class Skip(Exception):
    pass

def rust_ty(t):
    if t not in DWARF2RUST: raise Skip(f"unmapped scalar type {t!r}")
    return DWARF2RUST[t]

def c_ty(t):
    if t not in DWARF2C: raise Skip(f"unmapped scalar type {t!r}")
    return DWARF2C[t]

# One encoded argument: declarations + prelude (before call) + Arg expr + postlude (after).
Enc = namedtuple("Enc", "rust_param c_param prelude expr postlude")

def buf_len_expr(node, elem_size):
    sk = node.get("size_kind")
    if sk == "const":
        return str(node.get("const_size", elem_size))
    if sk in ("from_arg", "from_arg_pointee"):
        idx = node.get("size_arg_index")
        if idx is None: raise Skip("buffer length from_arg without index")
        return f"(a{idx} as usize) * {elem_size}"
    raise Skip(f"buffer size_kind {sk!r} unsupported")

def encode_arg(node, pname, is_free, len_override=None):
    # len_override: config-supplied element-count arg index for a buffer whose length
    # the inference could not recover (size_kind fell back to const — e.g. an array
    # that flows through an indirect call). Takes precedence over the node's size_kind.
    k = node.get("kind")
    if k == "handle":
        hc = node["handle_class"]
        rel = "true" if is_free else "false"
        return Enc(f"{pname}: *mut c_void", f"struct {hc} * {pname}", [],
                   f"Arg::Handle {{ class: {class_const(hc)}, token: {pname} as u64, release: {rel} }}", [])
    if k == "scalar":
        t = node.get("type", "")
        if t == "double": return Enc(f"{pname}: f64", f"double {pname}", [], f"Arg::F64({pname})", [])
        if t == "float":  return Enc(f"{pname}: f32", f"float {pname}", [], f"Arg::F32({pname})", [])
        # An unmapped by-value scalar of size 4 is a C enum (DWARF names it by its enum tag, e.g.
        # gsl_integration_qawo_enum). C enums have int semantics and pass as int, so marshal it as a
        # signed int; declare the shim param `int` (ABI-compatible with the real `enum` parameter).
        if t not in DWARF2RUST and node.get("size") == 4:
            return Enc(f"{pname}: c_int", f"int {pname}", [], f"Arg::I32({pname} as i32)", [])
        rty, cty = rust_ty(t), c_ty(t)
        if t in SIGNED:   enc = f"Arg::I32({pname} as i32)"
        elif t in UNSIGNED: enc = f"Arg::I32({pname} as u32 as i32)"
        else: raise Skip(f"scalar {t!r} not int/float")
        return Enc(f"{pname}: {rty}", f"{cty} {pname}", [], enc, [])
    if k == "ptr":
        pointee = (node.get("pointee") or [None])[0]
        if not pointee or pointee.get("kind") != "scalar":
            raise Skip("pointer to non-scalar (struct/opaque) buffer")
        et = pointee.get("type", "")
        esz = pointee.get("size", 0) or 0
        c_elem = c_ty(et)
        r_elem = rust_ty(et)
        d = node.get("dir")
        ov_len = f"(a{len_override} as usize) * {esz}" if len_override is not None else None
        if d == "in":
            length = ov_len if ov_len else buf_len_expr(node, esz)
            pre = [f"let {pname}_b = unsafe {{ core::slice::from_raw_parts({pname} as *const u8, {length}) }};"]
            return Enc(f"{pname}: *const {r_elem}", f"const {c_elem} * {pname}", pre, f"Arg::Buf({pname}_b)", [])
        if d in ("out", "inout"):
            # array out/inout when a length override is given (caller-owned buffer)
            if ov_len:
                mk = "InOut" if d == "inout" else "Out"
                pre = [f"let {pname}_b = unsafe {{ core::slice::from_raw_parts_mut({pname} as *mut u8, {ov_len}) }};"]
                return Enc(f"{pname}: *mut {r_elem}", f"{c_elem} * {pname}", pre,
                           f"Arg::{mk} {{ dst: {pname}_b, len: OutLen::Cap }}", [])
            # single scalar out (array-out/inout without an override not in this version)
            if node.get("size_kind") == "const" and int(node.get("const_size", esz)) == esz and et in OUT_ELEM:
                bsz, srcty, castty = OUT_ELEM[et]
                cast = "" if srcty == castty else f" as {castty}"
                pre = [f"let mut {pname}_o = [0u8; {bsz}];"]
                expr = f"Arg::Out {{ dst: &mut {pname}_o, len: OutLen::Cap }}"
                post = [f"if !{pname}.is_null() {{ unsafe {{ *{pname} = {srcty}::from_le_bytes({pname}_o){cast}; }} }}"]
                return Enc(f"{pname}: *mut {r_elem}", f"{c_elem} * {pname}", pre, expr, post)
            raise Skip(f"out buffer (dir={d}, size_kind={node.get('size_kind')}) not single-scalar")
        raise Skip(f"pointer dir {d!r} unsupported")
    raise Skip(f"arg kind {k!r} unsupported")

def c_ret_spelling(rec):
    r = rec["ret"]
    if r["kind"] == "void":   return "void"
    if r["kind"] == "handle": return f"struct {r['handle_class']} *"
    if r["kind"] == "scalar": return c_ty(r.get("type", ""))
    raise Skip(f"return kind {r['kind']!r} unsupported")

def ret_pieces(rec, args_literal, lind):
    """-> (rust_ret_arrow, call_stmt, final_expr). final_expr is '' for void.
    The call result is bound to `_r` (except void); postludes run between the two."""
    r = rec["ret"]; rk = r["kind"]
    if rk == "void":
        return ("", f'let _ = call("{lind}", {args_literal});', "")
    if rk == "handle":
        cc = class_const(r["handle_class"])
        return ("-> *mut c_void", f'let _r = call_handle("{lind}", {args_literal}, {cc});', "_r as *mut c_void")
    if rk == "scalar":
        t = r.get("type", "")
        if t == "double":
            return ("-> f64", f'let _r = call_f64("{lind}", {args_literal});', "_r")
        if t == "float":
            return ("-> f32", f'let _r = call_f32("{lind}", {args_literal});', "_r")
        rty = rust_ty(t)
        if t in SIGNED:
            return (f"-> {rty}", f'let _r = call("{lind}", {args_literal});', f"_r as {rty}")
        if t in UNSIGNED:
            return (f"-> {rty}", f'let _r = call("{lind}", {args_literal});', f"(_r as u64 & 0xFFFF_FFFF) as {rty}")
        raise Skip(f"return {t!r} not int/float")
    raise Skip(f"return kind {rk!r} unsupported")

def assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, postludes, final_expr):
    lines = list(preludes) + [call_stmt] + list(postludes)
    if final_expr:
        lines.append(final_expr)
    body = "".join(f"    {ln}\n" for ln in lines)
    tail = f" {ret_arrow}" if ret_arrow else ""
    return (f"#[unsafe(no_mangle)]\npub extern \"C\" fn {name}({', '.join(rust_params)}){tail} {{\n{body}}}")

# --- callbacks (guest->host upcalls) -------------------------------------------
# A `callback` arg means the app passes a carrier struct (e.g. gsl_function) holding a
# native function pointer the sandboxed library invokes. We build the carrier ENTIRELY
# inside the guest around an exported trampoline; the trampoline upcalls to the host,
# which runs the app's real function natively. The crossing rides the integer-only
# __lind_upcall ABI (the double is passed by guest address) — no engine change.
# This phase supports the ONE-SHOT gsl_function family (signature double(double,void*)).

def carrier_rust_struct(carrier):   # "gsl_function" -> "GslFunction"
    return "".join(p.capitalize() for p in carrier.split("_"))

def callback_infra_rust(carrier, spec):
    """Shared Rust infra for one carrier, emitted ONCE: the repr(C) carrier mirror, the
    active-integrand stack, the RAII guard, the slot handler, and the registration hook
    lib() calls. Mirrors the hand lib.rs gsl_function_upcall + integration.rs ActiveGuard."""
    if spec.get("kind") == "vector":
        return callback_vector_infra_rust_one(carrier, spec)
    if spec.get("kind") == "fdf":
        return callback_fdf_infra_rust(carrier, spec)
    if spec.get("kind") == "vhandle":
        return callback_vhandle_infra_rust(carrier, spec)
    s, g = carrier_rust_struct(carrier), carrier_rust_struct(carrier) + "Guard"
    stack, slot, handler = spec["active_stack"], spec["slot"], spec["handler"]
    return f'''// --- @generated callback infra for {carrier}: double(double, void*) ---
#[repr(C)]
struct {s} {{ function: usize, params: usize }}

thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}

// RAII: the active integrand for the duration of one guest call; popped on drop (unwind-safe).
struct {g};
impl {g} {{
    // oneshot: read the carrier the app just passed and push it active.
    fn new(f: *const {s}) -> Self {{
        let (fp, pp) = unsafe {{ ((*f).function, (*f).params) }};
        Self::from_parts(fp, pp)
    }}
    // stored: push an already-decoded (fn addr, params addr) active (re-used around each iterate).
    fn from_parts(fp: usize, pp: usize) -> Self {{
        {stack}.with(|st| st.borrow_mut().push((fp, pp)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|st| {{ st.borrow_mut().pop(); }}); }}
}}

// slot {slot}: the trampoline hands us the guest address of a scratch `double` = x.
// Run the app's real function natively and write f(x) back into the same 8 bytes.
fn {handler}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let addr = a[0];
    let xb = match ctx.read_bytes(addr, 8) {{ Some(b) if b.len() == 8 => b, _ => return 0 }};
    let x = f64::from_le_bytes(xb.try_into().unwrap());
    let (fp, pp) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0)));
    let y = if fp != 0 {{
        let f: extern "C" fn(f64, *mut c_void) -> f64 = unsafe {{ core::mem::transmute(fp) }};
        f(x, pp as *mut c_void)
    }} else {{ 0.0 }};
    ctx.write_bytes(addr, &y.to_le_bytes());
    0
}}
'''

def callback_register_rust(carriers):
    """ONE registration hook for all carriers, called from lib()'s init before sandbox start.
    (Replaces the per-carrier hook so emitting several carriers doesn't collide.)"""
    out = []
    for c in carriers:
        sp = CALLBACKS[c]
        # A carrier with a `slots` dict wires three handlers (fdf scalar, or vhandle multiroot_fdf);
        # otherwise a single slot/handler (scalar/vector/vhandle multiroot_f).
        if "slots" in sp:
            for role in ("f", "df", "fdf"):
                out.append(f"    register_upcall({sp['slots'][role]}, Box::new({sp['handlers'][role]}));")
        else:
            out.append(f"    register_upcall({sp['slot']}, Box::new({sp['handler']}));")
    return ("// Called from lib()'s init, BEFORE the sandbox is created.\n"
            "pub fn register_callback_upcalls() {\n" + "\n".join(out) + "\n}\n")

def callback_stored_infra_rust():
    """Shared store for STORED-lifetime callbacks, emitted ONCE when any stored family exists:
    consumer-handle token -> (integrand fn addr, params addr). Bound at `_set`, replayed around
    every `_iterate` (via <Carrier>Guard::from_parts), dropped at `_free`. Keyed by the handle
    token so distinct solvers coexist. Uses HashMap/Mutex/OnceLock from lib.rs scope."""
    return ('// --- @generated stored-callback binding store (shared by root/min solvers) ---\n'
            'static CALLBACK_STORED_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize)>>> = OnceLock::new();\n'
            'fn callback_stored_fns() -> &\'static Mutex<HashMap<u64, (usize, usize)>> {\n'
            '    CALLBACK_STORED_FNS.get_or_init(|| Mutex::new(HashMap::new()))\n'
            '}\n')

def callback_fdf_infra_rust(carrier, spec):
    """Rust infra for an FDF carrier (3 scalar callbacks f/df/fdf), emitted ONCE: the active stack
    (4-tuple (f,df,fdf,params)), the RAII guard, and the three slot handlers. f/df are the scalar
    double->double shape (like gsl_function_upcall); fdf writes two outputs. The carrier is built
    in-guest around three trampolines; the (f,df,fdf,params) binding is held in the fdf store."""
    g = carrier_rust_struct(carrier) + "Guard"
    stack = spec["active_stack"]; sl = spec["slots"]; hd = spec["handlers"]
    return f'''// --- @generated fdf callback infra for {carrier}: f/df: double(double,void*), fdf writes both ---
thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize, usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}

// RAII: push the active (f, df, fdf, params) for one guest call (set/iterate), pop on drop.
struct {g};
impl {g} {{
    fn from_parts(ff: usize, df: usize, fdf: usize, pp: usize) -> Self {{
        {stack}.with(|st| st.borrow_mut().push((ff, df, fdf, pp)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|st| {{ st.borrow_mut().pop(); }}); }}
}}

// slot {sl['f']}: f(x) — scratch `double` = x; run native f, write f(x) back.
fn {hd['f']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let addr = a[0];
    let xb = match ctx.read_bytes(addr, 8) {{ Some(b) if b.len() == 8 => b, _ => return 0 }};
    let x = f64::from_le_bytes(xb.try_into().unwrap());
    let (ff, _df, _fdf, pp) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0, 0, 0)));
    let y = if ff != 0 {{
        let f: extern "C" fn(f64, *mut c_void) -> f64 = unsafe {{ core::mem::transmute(ff) }};
        f(x, pp as *mut c_void)
    }} else {{ 0.0 }};
    ctx.write_bytes(addr, &y.to_le_bytes());
    0
}}

// slot {sl['df']}: df(x) — scratch `double` = x; run native df, write df(x) back.
fn {hd['df']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let addr = a[0];
    let xb = match ctx.read_bytes(addr, 8) {{ Some(b) if b.len() == 8 => b, _ => return 0 }};
    let x = f64::from_le_bytes(xb.try_into().unwrap());
    let (_ff, df, _fdf, pp) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0, 0, 0)));
    let y = if df != 0 {{
        let f: extern "C" fn(f64, *mut c_void) -> f64 = unsafe {{ core::mem::transmute(df) }};
        f(x, pp as *mut c_void)
    }} else {{ 0.0 }};
    ctx.write_bytes(addr, &y.to_le_bytes());
    0
}}

// slot {sl['fdf']}: fdf(x) -> (f, df) — scratch `[ x | f | df ]`; run native fdf, write f@8, df@16.
fn {hd['fdf']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let addr = a[0];
    let xb = match ctx.read_bytes(addr, 8) {{ Some(b) if b.len() == 8 => b, _ => return 0 }};
    let x = f64::from_le_bytes(xb.try_into().unwrap());
    let (_ff, _df, fdf, pp) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0, 0, 0)));
    let (mut fv, mut dv) = (0f64, 0f64);
    if fdf != 0 {{
        let f: extern "C" fn(f64, *mut c_void, *mut f64, *mut f64) =
            unsafe {{ core::mem::transmute(fdf) }};
        f(x, pp as *mut c_void, &mut fv, &mut dv);
    }}
    ctx.write_bytes(addr + 8, &fv.to_le_bytes());
    ctx.write_bytes(addr + 16, &dv.to_le_bytes());
    0
}}
'''

def callback_fdf_store_rust():
    """Shared store for FDF stored families, emitted ONCE: solver token -> (f, df, fdf, params)."""
    return ('// --- @generated fdf-callback binding store (shared by root_fdfsolver) ---\n'
            'static CALLBACK_FDF_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize, usize, usize)>>> = OnceLock::new();\n'
            'fn callback_fdf_fns() -> &\'static Mutex<HashMap<u64, (usize, usize, usize, usize)>> {\n'
            '    CALLBACK_FDF_FNS.get_or_init(|| Mutex::new(HashMap::new()))\n'
            '}\n')

def callback_vhandle_store_rust():
    """Shared infra for VHANDLE families (gsl_vector handle callbacks), emitted ONCE: the solver
    token -> (f, params, n) binding store, PLUS the BORROWED map + borrowed_contains() that the
    vector module's gsl_vector_get/set consult to serve a host-side borrowed vector during a
    callback (so the app's element access never re-enters the locked sandbox). See the Phase 7 spike."""
    return (
        '// --- @generated vhandle-callback binding store (shared by multiroot/multimin/multifit) ---\n'
        'static CALLBACK_VHANDLE_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize, usize)>>> = OnceLock::new();\n'
        'fn callback_vhandle_fns() -> &\'static Mutex<HashMap<u64, (usize, usize, usize)>> {\n'
        '    CALLBACK_VHANDLE_FNS.get_or_init(|| Mutex::new(HashMap::new()))\n'
        '}\n\n'
        '// Host-borrowed vectors live only for one callback: sentinel (== host *f64 of a copied\n'
        '// buffer) -> element count. The vector module\'s gsl_vector_get/set check this BEFORE the\n'
        '// sandbox path, so the app\'s element access during a callback hits host memory and never\n'
        '// re-enters the (locked) sandbox.\n'
        'thread_local! {\n'
        '    static CALLBACK_BORROWED: core::cell::RefCell<HashMap<usize, usize>> =\n'
        '        core::cell::RefCell::new(HashMap::new());\n'
        '}\n'
        '/// True if `v` is a currently-borrowed host vector (used by gsl_vector_get/set).\n'
        'pub(crate) fn borrowed_contains(v: usize) -> bool {\n'
        '    CALLBACK_BORROWED.with(|b| b.borrow().contains_key(&v))\n'
        '}\n')

def callback_vhandle_fdf_store_rust():
    """Shared infra for VHANDLE-FDF families (multiroot_fdf/multifit), emitted ONCE: the solver token
    -> (f, df, fdf, params, n) binding store, PLUS the BORROWED_MAT map + borrowed_mat_cols() that the
    matrix module's gsl_matrix_get/set consult to serve a host-side borrowed Jacobian during a
    callback (row-major, `cols` columns; element [i][j] at sentinel + i*cols + j)."""
    return (
        '// --- @generated vhandle-fdf binding store (shared by multiroot_fdf/multifit) ---\n'
        'static CALLBACK_VHANDLE_FDF_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize, usize, usize, usize)>>> = OnceLock::new();\n'
        'fn callback_vhandle_fdf_fns() -> &\'static Mutex<HashMap<u64, (usize, usize, usize, usize, usize)>> {\n'
        '    CALLBACK_VHANDLE_FDF_FNS.get_or_init(|| Mutex::new(HashMap::new()))\n'
        '}\n\n'
        '// Host-borrowed Jacobian matrices for one callback: sentinel (== host *f64 of a row-major\n'
        '// buffer) -> columns. gsl_matrix_get/set check this BEFORE the sandbox path (element [i][j]\n'
        '// at sentinel + i*cols + j), so the app\'s matrix writes hit host memory, no sandbox re-entry.\n'
        'thread_local! {\n'
        '    static BORROWED_MAT: core::cell::RefCell<HashMap<usize, usize>> =\n'
        '        core::cell::RefCell::new(HashMap::new());\n'
        '}\n'
        '/// Columns of a currently-borrowed host matrix, or None (used by gsl_matrix_get/set).\n'
        'pub(crate) fn borrowed_mat_cols(m: usize) -> Option<usize> {\n'
        '    BORROWED_MAT.with(|b| b.borrow().get(&m).copied())\n'
        '}\n')

def callback_vhandle_fdf_infra_rust(carrier, spec):
    """Per-carrier Rust infra for a VHANDLE-FDF carrier (3 callbacks f/df/fdf). The active binding is a
    5-tuple (f,df,fdf,params,n); f writes a gsl_vector, df writes a gsl_matrix Jacobian, fdf both. The
    handler reads n from the active tuple (so the fdf trampoline can pass 3 pointers x/f/J). Models the
    proven Phase-7 matrix spike. Vector element [i] at data+i*stride*8; matrix [i][j] at data+(i*tda+j)*8."""
    g = carrier_rust_struct(carrier) + "Guard"
    stack = spec["active_stack"]; pfx = spec["helper_prefix"]; sl = spec["slots"]; hd = spec["handlers"]
    return f'''// --- @generated vhandle-fdf callback infra for {carrier}: f (gsl_vector) + df/fdf (gsl_matrix Jacobian) ---
thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize, usize, usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}
// RAII: push the active (f, df, fdf, params, n) for one guest call (set/iterate), pop on drop.
struct {g};
impl {g} {{
    fn from_parts(f: usize, df: usize, fdf: usize, pp: usize, n: usize) -> Self {{
        {stack}.with(|s| s.borrow_mut().push((f, df, fdf, pp, n)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|s| {{ s.borrow_mut().pop(); }}); }}
}}

#[inline] fn {pfx}_u32le(b: &[u8]) -> u32 {{ u32::from_le_bytes(b.try_into().unwrap()) }}
// (stride, data) of a guest gsl_vector header (wasm32: size@0,stride@4,data@8).
fn {pfx}_vec_hdr(ctx: &UpcallCtx, p: i32) -> Option<(i32, i32)> {{
    let h = ctx.read_bytes(p, 12)?; if h.len() != 12 {{ return None; }}
    Some(({pfx}_u32le(&h[4..8]) as i32, {pfx}_u32le(&h[8..12]) as i32))
}}
// (tda, data) of a guest gsl_matrix header (wasm32: size1@0,size2@4,tda@8,data@12).
fn {pfx}_mat_hdr(ctx: &UpcallCtx, p: i32) -> Option<(i32, i32)> {{
    let h = ctx.read_bytes(p, 16)?; if h.len() != 16 {{ return None; }}
    Some(({pfx}_u32le(&h[8..12]) as i32, {pfx}_u32le(&h[12..16]) as i32))
}}
fn {pfx}_read_vec(ctx: &UpcallCtx, p: i32, n: usize) -> Option<Vec<f64>> {{
    let (stride, data) = {pfx}_vec_hdr(ctx, p)?;
    let mut v = vec![0f64; n];
    for i in 0..n {{
        let b = ctx.read_bytes(data + (i as i32) * stride * 8, 8)?;
        if b.len() != 8 {{ return None; }}
        v[i] = f64::from_le_bytes(b.try_into().unwrap());
    }}
    Some(v)
}}
fn {pfx}_write_vec(ctx: &UpcallCtx, p: i32, buf: &[f64]) {{
    if let Some((stride, data)) = {pfx}_vec_hdr(ctx, p) {{
        for (i, x) in buf.iter().enumerate() {{ ctx.write_bytes(data + (i as i32) * stride * 8, &x.to_le_bytes()); }}
    }}
}}
fn {pfx}_write_mat(ctx: &UpcallCtx, p: i32, buf: &[f64], n: usize) {{
    if let Some((tda, data)) = {pfx}_mat_hdr(ctx, p) {{
        for i in 0..n {{ for j in 0..n {{
            ctx.write_bytes(data + ((i as i32) * tda + j as i32) * 8, &buf[i * n + j].to_le_bytes());
        }} }}
    }}
}}

// slot {sl['f']}: f(x, params, f_vec) — vector residual copy-out.
fn {hd['f']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, fv) = (a[0], a[1]);
    let (f, _df, _fdf, pp, n) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, n) {{ Some(v) => v, None => return -1 }};
    let mut fbuf = vec![0f64; n];
    let (xs, fs) = (xbuf.as_ptr() as usize, fbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.insert(xs, n); m.insert(fs, n); }});
    let st = if f != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int = unsafe {{ core::mem::transmute(f) }};
        g(xs as *const c_void, pp as *mut c_void, fs as *mut c_void)
    }} else {{ -1 }};
    {pfx}_write_vec(ctx, fv, &fbuf);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&fs); }});
    st as i32
}}

// slot {sl['df']}: df(x, params, J) — Jacobian gsl_matrix copy-out.
fn {hd['df']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, jv) = (a[0], a[1]);
    let (_f, df, _fdf, pp, n) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, n) {{ Some(v) => v, None => return -1 }};
    let mut jbuf = vec![0f64; n * n];
    let (xs, js) = (xbuf.as_ptr() as usize, jbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().insert(xs, n); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().insert(js, n); }});
    let st = if df != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int = unsafe {{ core::mem::transmute(df) }};
        g(xs as *const c_void, pp as *mut c_void, js as *mut c_void)
    }} else {{ -1 }};
    {pfx}_write_mat(ctx, jv, &jbuf, n);
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().remove(&xs); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().remove(&js); }});
    st as i32
}}

// slot {sl['fdf']}: fdf(x, params, f_vec, J) — both at once.
fn {hd['fdf']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, fv, jv) = (a[0], a[1], a[2]);
    let (_f, _df, fdf, pp, n) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, n) {{ Some(v) => v, None => return -1 }};
    let mut fbuf = vec![0f64; n];
    let mut jbuf = vec![0f64; n * n];
    let (xs, fs, js) = (xbuf.as_ptr() as usize, fbuf.as_mut_ptr() as usize, jbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.insert(xs, n); m.insert(fs, n); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().insert(js, n); }});
    let st = if fdf != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void, *mut c_void) -> c_int =
            unsafe {{ core::mem::transmute(fdf) }};
        g(xs as *const c_void, pp as *mut c_void, fs as *mut c_void, js as *mut c_void)
    }} else {{ -1 }};
    {pfx}_write_vec(ctx, fv, &fbuf);
    {pfx}_write_mat(ctx, jv, &jbuf, n);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&fs); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().remove(&js); }});
    st as i32
}}
'''

def callback_vhandle_multifit_store_rust():
    """Shared store for multifit (nonlinear least squares), emitted ONCE: solver token ->
    (f, df, fdf, params, n, p). multifit is the only family with BOTH n (residuals) and p (params),
    so the binding is a 6-tuple. BORROWED_MAT/borrowed_mat_cols come from the fdf store (shared)."""
    return (
        '// --- @generated multifit binding store (nonlinear least squares; 6-tuple with n and p) ---\n'
        'static CALLBACK_VHANDLE_MULTIFIT_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize, usize, usize, usize, usize)>>> = OnceLock::new();\n'
        'fn callback_vhandle_multifit_fns() -> &\'static Mutex<HashMap<u64, (usize, usize, usize, usize, usize, usize)>> {\n'
        '    CALLBACK_VHANDLE_MULTIFIT_FNS.get_or_init(|| Mutex::new(HashMap::new()))\n'
        '}\n')

def callback_vhandle_multifit_infra_rust(carrier, spec):
    """Rust infra for handler_shape multifit_fdf: residual f (gsl_vector, length n), Jacobian df
    (gsl_matrix, n rows x p cols), and fdf (both). x is a p-vector; the binding is a 6-tuple
    (f,df,fdf,params,n,p). Reuses CALLBACK_BORROWED (vectors) + BORROWED_MAT (the n x p Jacobian)."""
    g = carrier_rust_struct(carrier) + "Guard"
    stack = spec["active_stack"]; pfx = spec["helper_prefix"]; sl = spec["slots"]; hd = spec["handlers"]
    return f'''// --- @generated multifit callback infra for {carrier}: residual (gsl_vector n) + Jacobian (gsl_matrix n x p) ---
thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize, usize, usize, usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}
struct {g};
impl {g} {{
    fn from_parts(f: usize, df: usize, fdf: usize, pp: usize, n: usize, p: usize) -> Self {{
        {stack}.with(|s| s.borrow_mut().push((f, df, fdf, pp, n, p)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|s| {{ s.borrow_mut().pop(); }}); }}
}}

#[inline] fn {pfx}_u32le(b: &[u8]) -> u32 {{ u32::from_le_bytes(b.try_into().unwrap()) }}
fn {pfx}_vec_hdr(ctx: &UpcallCtx, q: i32) -> Option<(i32, i32)> {{
    let h = ctx.read_bytes(q, 12)?; if h.len() != 12 {{ return None; }}
    Some(({pfx}_u32le(&h[4..8]) as i32, {pfx}_u32le(&h[8..12]) as i32))
}}
fn {pfx}_mat_hdr(ctx: &UpcallCtx, q: i32) -> Option<(i32, i32)> {{
    let h = ctx.read_bytes(q, 16)?; if h.len() != 16 {{ return None; }}
    Some(({pfx}_u32le(&h[8..12]) as i32, {pfx}_u32le(&h[12..16]) as i32))
}}
fn {pfx}_read_vec(ctx: &UpcallCtx, q: i32, len: usize) -> Option<Vec<f64>> {{
    let (stride, data) = {pfx}_vec_hdr(ctx, q)?;
    let mut v = vec![0f64; len];
    for i in 0..len {{
        let b = ctx.read_bytes(data + (i as i32) * stride * 8, 8)?;
        if b.len() != 8 {{ return None; }}
        v[i] = f64::from_le_bytes(b.try_into().unwrap());
    }}
    Some(v)
}}
fn {pfx}_write_vec(ctx: &UpcallCtx, q: i32, buf: &[f64]) {{
    if let Some((stride, data)) = {pfx}_vec_hdr(ctx, q) {{
        for (i, x) in buf.iter().enumerate() {{ ctx.write_bytes(data + (i as i32) * stride * 8, &x.to_le_bytes()); }}
    }}
}}
// write a row-major (rows x cols) host buffer into a guest gsl_matrix.
fn {pfx}_write_mat(ctx: &UpcallCtx, q: i32, buf: &[f64], rows: usize, cols: usize) {{
    if let Some((tda, data)) = {pfx}_mat_hdr(ctx, q) {{
        for i in 0..rows {{ for j in 0..cols {{
            ctx.write_bytes(data + ((i as i32) * tda + j as i32) * 8, &buf[i * cols + j].to_le_bytes());
        }} }}
    }}
}}

// slot {sl['f']}: f(x, params, f_resid) — x is a p-vector in, residual is an n-vector out.
fn {hd['f']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, fv) = (a[0], a[1]);
    let (f, _df, _fdf, pp, n, p) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, p) {{ Some(v) => v, None => return -1 }};
    let mut fbuf = vec![0f64; n];
    let (xs, fs) = (xbuf.as_ptr() as usize, fbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.insert(xs, p); m.insert(fs, n); }});
    let st = if f != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int = unsafe {{ core::mem::transmute(f) }};
        g(xs as *const c_void, pp as *mut c_void, fs as *mut c_void)
    }} else {{ -1 }};
    {pfx}_write_vec(ctx, fv, &fbuf);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&fs); }});
    st as i32
}}

// slot {sl['df']}: df(x, params, J) — Jacobian (n rows x p cols) matrix out.
fn {hd['df']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, jv) = (a[0], a[1]);
    let (_f, df, _fdf, pp, n, p) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, p) {{ Some(v) => v, None => return -1 }};
    let mut jbuf = vec![0f64; n * p];
    let (xs, js) = (xbuf.as_ptr() as usize, jbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().insert(xs, p); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().insert(js, p); }});   // cols = p
    let st = if df != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int = unsafe {{ core::mem::transmute(df) }};
        g(xs as *const c_void, pp as *mut c_void, js as *mut c_void)
    }} else {{ -1 }};
    {pfx}_write_mat(ctx, jv, &jbuf, n, p);
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().remove(&xs); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().remove(&js); }});
    st as i32
}}

// slot {sl['fdf']}: fdf(x, params, f_resid, J) — residual (n) + Jacobian (n x p) at once.
fn {hd['fdf']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, fv, jv) = (a[0], a[1], a[2]);
    let (_f, _df, fdf, pp, n, p) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, p) {{ Some(v) => v, None => return -1 }};
    let mut fbuf = vec![0f64; n];
    let mut jbuf = vec![0f64; n * p];
    let (xs, fs, js) = (xbuf.as_ptr() as usize, fbuf.as_mut_ptr() as usize, jbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.insert(xs, p); m.insert(fs, n); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().insert(js, p); }});
    let st = if fdf != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void, *mut c_void) -> c_int =
            unsafe {{ core::mem::transmute(fdf) }};
        g(xs as *const c_void, pp as *mut c_void, fs as *mut c_void, js as *mut c_void)
    }} else {{ -1 }};
    {pfx}_write_vec(ctx, fv, &fbuf);
    {pfx}_write_mat(ctx, jv, &jbuf, n, p);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&fs); }});
    BORROWED_MAT.with(|b| {{ b.borrow_mut().remove(&js); }});
    st as i32
}}
'''

def callback_vhandle_multimin_fdf_infra_rust(carrier, spec):
    """Rust infra for a VHANDLE carrier with handler_shape multimin_fdf (gradient minimization): a
    3-callback carrier where f is scalar-out (double f(x,void*)), df writes a gsl_vector GRADIENT
    (void df(x,void*,gsl_vector*)), and fdf writes both a scalar (double* f) and the gradient vector.
    Reuses the 5-tuple (f,df,fdf,params,n) store; all copy-out is vectors (no matrix)."""
    g = carrier_rust_struct(carrier) + "Guard"
    stack = spec["active_stack"]; pfx = spec["helper_prefix"]; sl = spec["slots"]; hd = spec["handlers"]
    return f'''// --- @generated vhandle-fdf (multimin) callback infra for {carrier}: f scalar + df/fdf gsl_vector gradient ---
thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize, usize, usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}
struct {g};
impl {g} {{
    fn from_parts(f: usize, df: usize, fdf: usize, pp: usize, n: usize) -> Self {{
        {stack}.with(|s| s.borrow_mut().push((f, df, fdf, pp, n)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|s| {{ s.borrow_mut().pop(); }}); }}
}}

#[inline] fn {pfx}_u32le(b: &[u8]) -> u32 {{ u32::from_le_bytes(b.try_into().unwrap()) }}
fn {pfx}_vec_hdr(ctx: &UpcallCtx, p: i32) -> Option<(i32, i32)> {{
    let h = ctx.read_bytes(p, 12)?; if h.len() != 12 {{ return None; }}
    Some(({pfx}_u32le(&h[4..8]) as i32, {pfx}_u32le(&h[8..12]) as i32))
}}
fn {pfx}_read_vec(ctx: &UpcallCtx, p: i32, n: usize) -> Option<Vec<f64>> {{
    let (stride, data) = {pfx}_vec_hdr(ctx, p)?;
    let mut v = vec![0f64; n];
    for i in 0..n {{
        let b = ctx.read_bytes(data + (i as i32) * stride * 8, 8)?;
        if b.len() != 8 {{ return None; }}
        v[i] = f64::from_le_bytes(b.try_into().unwrap());
    }}
    Some(v)
}}
fn {pfx}_write_vec(ctx: &UpcallCtx, p: i32, buf: &[f64]) {{
    if let Some((stride, data)) = {pfx}_vec_hdr(ctx, p) {{
        for (i, x) in buf.iter().enumerate() {{ ctx.write_bytes(data + (i as i32) * stride * 8, &x.to_le_bytes()); }}
    }}
}}

// slot {sl['f']}: f(x, params) -> double. a = [guest x*, guest &result].
fn {hd['f']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, rv) = (a[0], a[1]);
    let (f, _df, _fdf, pp, n) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, n) {{ Some(v) => v, None => return -1 }};
    let xs = xbuf.as_ptr() as usize;
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().insert(xs, n); }});
    let v = if f != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void) -> f64 = unsafe {{ core::mem::transmute(f) }};
        g(xs as *const c_void, pp as *mut c_void)
    }} else {{ 0.0 }};
    ctx.write_bytes(rv, &v.to_le_bytes());
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().remove(&xs); }});
    0
}}

// slot {sl['df']}: df(x, params, g) -> void; writes the gradient gsl_vector g.
fn {hd['df']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, gv) = (a[0], a[1]);
    let (_f, df, _fdf, pp, n) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, n) {{ Some(v) => v, None => return -1 }};
    let mut gbuf = vec![0f64; n];
    let (xs, gs) = (xbuf.as_ptr() as usize, gbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.insert(xs, n); m.insert(gs, n); }});
    if df != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut c_void) = unsafe {{ core::mem::transmute(df) }};
        g(xs as *const c_void, pp as *mut c_void, gs as *mut c_void);
    }}
    {pfx}_write_vec(ctx, gv, &gbuf);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&gs); }});
    0
}}

// slot {sl['fdf']}: fdf(x, params, *f, g) -> void; writes scalar *f and gradient g.
fn {hd['fdf']}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, rv, gv) = (a[0], a[1], a[2]);
    let (_f, _df, fdf, pp, n) = {stack}.with(|s| s.borrow().last().copied().unwrap_or((0, 0, 0, 0, 0)));
    let xbuf = match {pfx}_read_vec(ctx, xv, n) {{ Some(v) => v, None => return -1 }};
    let mut gbuf = vec![0f64; n];
    let mut fval = 0f64;
    let (xs, gs) = (xbuf.as_ptr() as usize, gbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.insert(xs, n); m.insert(gs, n); }});
    if fdf != 0 {{
        let g: extern "C" fn(*const c_void, *mut c_void, *mut f64, *mut c_void) =
            unsafe {{ core::mem::transmute(fdf) }};
        g(xs as *const c_void, pp as *mut c_void, &mut fval, gs as *mut c_void);
    }}
    ctx.write_bytes(rv, &fval.to_le_bytes());
    {pfx}_write_vec(ctx, gv, &gbuf);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.remove(&xs); m.remove(&gs); }});
    0
}}
'''

def callback_vhandle_multimin_f_infra_rust(carrier, spec):
    """Rust infra for a VHANDLE carrier with handler_shape multimin_f: double f(const gsl_vector* x,
    void* params) — a gsl_vector handle IN, a scalar OUT. Same 3-tuple store/guard as multiroot_f; the
    handler copies x into a host buffer (served to the app via CALLBACK_BORROWED), runs the app's f, and
    writes the returned double into a guest scratch slot (a[1]). n comes from the active binding."""
    g = carrier_rust_struct(carrier) + "Guard"
    stack, slot, handler = spec["active_stack"], spec["slot"], spec["handler"]
    return f'''// --- @generated vhandle callback infra for {carrier}: double f(const gsl_vector*, void*) ---
thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}
// RAII: push the active (f, params, n) for one guest call (set/iterate), pop on drop.
struct {g};
impl {g} {{
    fn from_parts(fp: usize, pp: usize, n: usize) -> Self {{
        {stack}.with(|st| st.borrow_mut().push((fp, pp, n)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|st| {{ st.borrow_mut().pop(); }}); }}
}}

// slot {slot}: multimin f(x, params) -> double. a = [guest x*, guest &result double]. n from the active binding.
fn {handler}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, rv) = (a[0], a[1]);
    let (fp, pp, n) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0, 0)));
    let (x_stride, x_data) = match ctx.read_bytes(xv, 12) {{
        Some(h) if h.len() == 12 => (
            u32::from_le_bytes(h[4..8].try_into().unwrap()) as i32,
            u32::from_le_bytes(h[8..12].try_into().unwrap()) as i32,
        ),
        _ => return -1,
    }};
    let mut xbuf = vec![0f64; n];
    for i in 0..n {{
        let off = x_data + (i as i32) * x_stride * 8;
        match ctx.read_bytes(off, 8) {{
            Some(b) if b.len() == 8 => xbuf[i] = f64::from_le_bytes(b.try_into().unwrap()),
            _ => return -1,
        }}
    }}
    let x_sent = xbuf.as_ptr() as usize;
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().insert(x_sent, n); }});
    let v = if fp != 0 {{
        // SAFETY: fp is the app's native objective; C ABI double(const gsl_vector*, void*).
        let f: extern "C" fn(*const c_void, *mut c_void) -> f64 = unsafe {{ core::mem::transmute(fp) }};
        f(x_sent as *const c_void, pp as *mut c_void)
    }} else {{ 0.0 }};
    ctx.write_bytes(rv, &v.to_le_bytes());   // host wrote f(x) into the guest scratch double
    CALLBACK_BORROWED.with(|b| {{ b.borrow_mut().remove(&x_sent); }});
    0
}}
'''

def callback_vhandle_infra_rust(carrier, spec):
    """Per-carrier Rust infra for a VHANDLE carrier: the active-binding stack, RAII guard, and the
    copy-in/out slot handler(s). `handler_shape` picks the ABI: multiroot_f (one callback, vec->vec),
    multimin_f (vec->scalar), or multiroot_fdf (three callbacks f/df/fdf, df/fdf write a gsl_matrix)."""
    shape = spec.get("handler_shape", "multiroot_f")
    if shape == "multiroot_fdf":
        return callback_vhandle_fdf_infra_rust(carrier, spec)
    if shape == "multifit_fdf":
        return callback_vhandle_multifit_infra_rust(carrier, spec)
    if shape == "multimin_fdf":
        return callback_vhandle_multimin_fdf_infra_rust(carrier, spec)
    if shape == "multimin_f":
        return callback_vhandle_multimin_f_infra_rust(carrier, spec)
    if shape != "multiroot_f":
        sys.exit(f"ERROR: unknown vhandle handler_shape {shape!r} for {carrier}")
    g = carrier_rust_struct(carrier) + "Guard"
    stack, slot, handler = spec["active_stack"], spec["slot"], spec["handler"]
    return f'''// --- @generated vhandle callback infra for {carrier}: int f(const gsl_vector*, void*, gsl_vector*) ---
thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}

// RAII: push the active (f, params, n) for one guest call (set/iterate), pop on drop.
struct {g};
impl {g} {{
    fn from_parts(fp: usize, pp: usize, n: usize) -> Self {{
        {stack}.with(|st| st.borrow_mut().push((fp, pp, n)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|st| {{ st.borrow_mut().pop(); }}); }}
}}

// slot {slot}: multiroot f(x, params, f). a = [guest x*, guest f*, n]. COPY-IN/OUT.
// Guest gsl_vector (wasm32): {{ size@0, stride@4, data@8 }} (4-byte fields); element i is a
// little-endian f64 at data + i*stride*8. Read x into a host buffer, run the app's native callback
// against host sentinels (its gsl_vector_get/set hit host memory via CALLBACK_BORROWED), write f back.
fn {handler}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let (xv, fv, n) = (a[0], a[1], a[2] as usize);
    let rd_hdr = |p: i32| -> Option<(i32, i32)> {{
        let h = ctx.read_bytes(p, 12)?;
        if h.len() != 12 {{ return None; }}
        let stride = u32::from_le_bytes(h[4..8].try_into().unwrap()) as i32;
        let data = u32::from_le_bytes(h[8..12].try_into().unwrap()) as i32;
        Some((stride, data))
    }};
    let (x_stride, x_data) = match rd_hdr(xv) {{ Some(v) => v, None => return -1 }};
    let (f_stride, f_data) = match rd_hdr(fv) {{ Some(v) => v, None => return -1 }};
    let mut xbuf = vec![0f64; n];
    for i in 0..n {{
        let off = x_data + (i as i32) * x_stride * 8;
        match ctx.read_bytes(off, 8) {{
            Some(b) if b.len() == 8 => xbuf[i] = f64::from_le_bytes(b.try_into().unwrap()),
            _ => return -1,
        }}
    }}
    let mut fbuf = vec![0f64; n];
    let (x_sent, f_sent) = (xbuf.as_mut_ptr() as usize, fbuf.as_mut_ptr() as usize);
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.insert(x_sent, n); m.insert(f_sent, n); }});
    let (fp, pp, _n) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0, 0)));
    let status = if fp != 0 {{
        // SAFETY: fp is the app's native callback; C ABI int(const gsl_vector*, void*, gsl_vector*).
        let f: extern "C" fn(*const c_void, *mut c_void, *mut c_void) -> c_int =
            unsafe {{ core::mem::transmute(fp) }};
        f(x_sent as *const c_void, pp as *mut c_void, f_sent as *mut c_void)
    }} else {{ -1 }};
    for i in 0..n {{
        let off = f_data + (i as i32) * f_stride * 8;
        ctx.write_bytes(off, &fbuf[i].to_le_bytes());
    }}
    CALLBACK_BORROWED.with(|b| {{ let mut m = b.borrow_mut(); m.remove(&x_sent); m.remove(&f_sent); }});
    status as i32
}}
'''

def callback_vhandle_infra_c(carrier, spec):
    """Per-carrier C infra for a VHANDLE carrier: the carrier struct + the exported vector-handle
    trampoline. The trampoline receives the guest gsl_vector pointers from GSL and upcalls with them
    + n (stashed in the carrier's params at set). Exported for the same fpcast reason as the others."""
    shape = spec.get("handler_shape", "multiroot_f")
    if shape == "multiroot_fdf":
        return callback_vhandle_fdf_infra_c(carrier, spec)
    if shape == "multifit_fdf":
        tag = spec["struct_tag"]; sl = spec["slots"]; tr = spec["trampolines"]
        return f'''// --- @generated multifit callback infra for {carrier} (residual gsl_vector + Jacobian gsl_matrix) ---
#include <stdint.h>
struct gsl_vector;                                      // incomplete; only pointers cross here
struct gsl_matrix;
struct {tag} {{
    int (*f)(const struct gsl_vector *x, void *params, struct gsl_vector *f);
    int (*df)(const struct gsl_vector *x, void *params, struct gsl_matrix *J);
    int (*fdf)(const struct gsl_vector *x, void *params, struct gsl_vector *f, struct gsl_matrix *J);
    size_t n;
    size_t p;
    void *params;
    size_t nevalf;                                      // GSL writes these eval counters
    size_t nevaldf;
}};
typedef struct {tag} {carrier};
__attribute__((export_name("{tr['f']}")))
int {tr['f']}(const struct gsl_vector *x, void *params, struct gsl_vector *f) {{
    (void)params; return __lind_upcall({sl['f']}, (int)(intptr_t)x, (int)(intptr_t)f, 0);
}}
__attribute__((export_name("{tr['df']}")))
int {tr['df']}(const struct gsl_vector *x, void *params, struct gsl_matrix *J) {{
    (void)params; return __lind_upcall({sl['df']}, (int)(intptr_t)x, (int)(intptr_t)J, 0);
}}
__attribute__((export_name("{tr['fdf']}")))
int {tr['fdf']}(const struct gsl_vector *x, void *params, struct gsl_vector *f, struct gsl_matrix *J) {{
    (void)params; return __lind_upcall({sl['fdf']}, (int)(intptr_t)x, (int)(intptr_t)f, (int)(intptr_t)J);
}}
'''
    if shape == "multimin_fdf":
        tag = spec["struct_tag"]; sl = spec["slots"]; tr = spec["trampolines"]
        return f'''// --- @generated vhandle-fdf (multimin) callback infra for {carrier} (f scalar + df/fdf gsl_vector gradient) ---
#include <stdint.h>
struct gsl_vector;                                      // incomplete; only pointers cross here
struct {tag} {{
    double (*f)(const struct gsl_vector *x, void *params);
    void (*df)(const struct gsl_vector *x, void *params, struct gsl_vector *g);
    void (*fdf)(const struct gsl_vector *x, void *params, double *f, struct gsl_vector *g);
    size_t n;
    void *params;
}};
typedef struct {tag} {carrier};
__attribute__((export_name("{tr['f']}")))
double {tr['f']}(const struct gsl_vector *x, void *params) {{
    (void)params; double io;
    __lind_upcall({sl['f']}, (int)(intptr_t)x, (int)(intptr_t)&io, 0);
    return io;
}}
__attribute__((export_name("{tr['df']}")))
void {tr['df']}(const struct gsl_vector *x, void *params, struct gsl_vector *g) {{
    (void)params; __lind_upcall({sl['df']}, (int)(intptr_t)x, (int)(intptr_t)g, 0);
}}
__attribute__((export_name("{tr['fdf']}")))
void {tr['fdf']}(const struct gsl_vector *x, void *params, double *f, struct gsl_vector *g) {{
    (void)params; double io;
    __lind_upcall({sl['fdf']}, (int)(intptr_t)x, (int)(intptr_t)&io, (int)(intptr_t)g);
    *f = io;
}}
'''
    if shape == "multimin_f":
        tag, slot, tramp = spec["struct_tag"], spec["slot"], spec["trampoline"]
        return f'''// --- @generated vhandle callback infra for {carrier} (shape: multimin_f) ---
#include <stdint.h>
struct gsl_vector;                                      // incomplete; only pointers cross here
struct {tag} {{ double (*f)(const struct gsl_vector *x, void *params); size_t n; void *params; }};
typedef struct {tag} {carrier};
__attribute__((export_name("{tramp}")))
double {tramp}(const struct gsl_vector *x, void *params) {{
    (void)params;
    double io;                                          // scratch for the scalar result
    __lind_upcall({slot}, (int)(intptr_t)x, (int)(intptr_t)&io, 0);
    return io;                                          // host wrote f(x) into io
}}
'''
    if shape != "multiroot_f":
        sys.exit(f"ERROR: unknown vhandle handler_shape {shape!r} for {carrier}")
    tag, slot, tramp = spec["struct_tag"], spec["slot"], spec["trampoline"]
    return f'''// --- @generated vhandle callback infra for {carrier} (shape: multiroot_f) ---
#include <stdint.h>
struct gsl_vector;                                      // incomplete; only pointers cross here
struct {tag} {{
    int (*f)(const struct gsl_vector *x, void *params, struct gsl_vector *f);
    size_t n;
    void *params;
}};
typedef struct {tag} {carrier};
__attribute__((export_name("{tramp}")))
int {tramp}(const struct gsl_vector *x, void *params, struct gsl_vector *f) {{
    size_t n = (size_t)(intptr_t)params;                // stashed at set
    return __lind_upcall({slot}, (int)(intptr_t)x, (int)(intptr_t)f, (int)n);
}}
'''

def callback_vhandle_fdf_infra_c(carrier, spec):
    """C infra for a VHANDLE-FDF carrier: the 3-callback carrier struct + three exported trampolines.
    f writes a gsl_vector, df/fdf a gsl_matrix. n is read host-side from the active binding (not passed),
    so the fdf trampoline can carry all three pointers x/f/J in the three upcall args."""
    tag = spec["struct_tag"]; sl = spec["slots"]; tr = spec["trampolines"]
    return f'''// --- @generated vhandle-fdf callback infra for {carrier} (f vec + df/fdf gsl_matrix) ---
#include <stdint.h>
struct gsl_vector;                                      // incomplete; only pointers cross here
struct gsl_matrix;
struct {tag} {{
    int (*f)(const struct gsl_vector *x, void *params, struct gsl_vector *f);
    int (*df)(const struct gsl_vector *x, void *params, struct gsl_matrix *J);
    int (*fdf)(const struct gsl_vector *x, void *params, struct gsl_vector *f, struct gsl_matrix *J);
    size_t n;
    void *params;
}};
typedef struct {tag} {carrier};
__attribute__((export_name("{tr['f']}")))
int {tr['f']}(const struct gsl_vector *x, void *params, struct gsl_vector *f) {{
    (void)params; return __lind_upcall({sl['f']}, (int)(intptr_t)x, (int)(intptr_t)f, 0);
}}
__attribute__((export_name("{tr['df']}")))
int {tr['df']}(const struct gsl_vector *x, void *params, struct gsl_matrix *J) {{
    (void)params; return __lind_upcall({sl['df']}, (int)(intptr_t)x, (int)(intptr_t)J, 0);
}}
__attribute__((export_name("{tr['fdf']}")))
int {tr['fdf']}(const struct gsl_vector *x, void *params, struct gsl_vector *f, struct gsl_matrix *J) {{
    (void)params; return __lind_upcall({sl['fdf']}, (int)(intptr_t)x, (int)(intptr_t)f, (int)(intptr_t)J);
}}
'''

def callback_fdf_infra_c(carrier, spec):
    """C infra for an FDF carrier: the carrier struct (f, df, fdf, params) + three exported
    trampolines. Exported (not static) for the same fpcast reason as the scalar trampoline."""
    tag = spec["struct_tag"]; sl = spec["slots"]; tr = spec["trampolines"]
    return f'''// --- @generated fdf callback infra for {carrier} ---
struct {tag} {{
    double (*f)(double x, void *params);
    double (*df)(double x, void *params);
    void (*fdf)(double x, void *params, double *f, double *df);
    void *params;
}};
typedef struct {tag} {carrier};
__attribute__((export_name("{tr['f']}")))
double {tr['f']}(double x, void *params) {{
    (void)params; double io = x;
    __lind_upcall({sl['f']}, (int)(intptr_t)&io, 0, 0);
    return io;
}}
__attribute__((export_name("{tr['df']}")))
double {tr['df']}(double x, void *params) {{
    (void)params; double io = x;
    __lind_upcall({sl['df']}, (int)(intptr_t)&io, 0, 0);
    return io;
}}
__attribute__((export_name("{tr['fdf']}")))
void {tr['fdf']}(double x, void *params, double *f, double *df) {{
    (void)params; double io[3]; io[0] = x; io[1] = 0; io[2] = 0;
    __lind_upcall({sl['fdf']}, (int)(intptr_t)io, 0, 0);
    *f = io[1]; *df = io[2];
}}
'''

def _vector_guard_rust(carrier, stack):
    """The RAII active-binding guard (from_parts(fp,pp) push/pop) — shared by all vector shapes."""
    g = carrier_rust_struct(carrier) + "Guard"
    return f'''thread_local! {{
    static {stack}: core::cell::RefCell<Vec<(usize, usize)>> =
        const {{ core::cell::RefCell::new(Vec::new()) }};
}}

// RAII: push the active (fn addr, params addr) for one guest call, pop on drop.
struct {g};
impl {g} {{
    fn from_parts(fp: usize, pp: usize) -> Self {{
        {stack}.with(|st| st.borrow_mut().push((fp, pp)));
        {g}
    }}
}}
impl Drop for {g} {{
    fn drop(&mut self) {{ {stack}.with(|st| {{ st.borrow_mut().pop(); }}); }}
}}
'''

def callback_vector_infra_rust_one(carrier, spec):
    """Shared Rust infra for a VECTOR carrier, emitted ONCE: the active-binding stack, the RAII
    guard, and the slot handler that marshals the vector across. `handler_shape` picks the ABI:
      ode   : int f(double t, const double y[], double dydt[], void*)  — vec in, vec out
      monte : double f(double *x, size_t dim, void*)                    — vec in, scalar out
    The carrier struct is built inside the guest (not mirrored here)."""
    stack, slot, handler = spec["active_stack"], spec["slot"], spec["handler"]
    shape = spec.get("handler_shape", "ode")
    guard = _vector_guard_rust(carrier, stack)
    if shape == "ode":
        body = f'''// slot {slot}: the trampoline packs `[ t | y[0..dim) ]` at a[0] and passes dim in a[1]. Read t
// and y, run the app's RHS natively to fill dydt, and write it back into the scratch's 2nd half.
fn {handler}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let addr = a[0];
    let dim = a[1] as usize;
    let total = ((1 + 2 * dim) * 8) as i32;
    let bytes = match ctx.read_bytes(addr, total) {{
        Some(b) if b.len() == total as usize => b,
        _ => return -1,
    }};
    let t = f64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let mut y = vec![0f64; dim];
    for i in 0..dim {{
        y[i] = f64::from_le_bytes(bytes[8 + 8 * i..16 + 8 * i].try_into().unwrap());
    }}
    let (fp, pp) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0)));
    if fp == 0 {{ return -1; }}
    let mut dydt = vec![0f64; dim];
    // SAFETY: fp is the app's RHS; C ABI int(double, const double*, double*, void*).
    let f: extern "C" fn(f64, *const f64, *mut f64, *mut c_void) -> c_int =
        unsafe {{ core::mem::transmute(fp) }};
    let status = f(t, y.as_ptr(), dydt.as_mut_ptr(), pp as *mut c_void);
    let mut out = Vec::with_capacity(dim * 8);
    for v in &dydt {{ out.extend_from_slice(&v.to_le_bytes()); }}
    ctx.write_bytes(addr + ((1 + dim) * 8) as i32, &out); // dydt into the scratch's 2nd half
    status as i32
}}
'''
    elif shape == "monte":
        body = f'''// slot {slot}: the trampoline packs `[ x[0..dim) ]` at a[0] and passes dim in a[1]. Read x,
// run the app's integrand natively (scalar out), and write the value back into scratch[dim].
fn {handler}(ctx: &UpcallCtx, a: [i32; 3]) -> i32 {{
    let addr = a[0];
    let dim = a[1] as usize;
    let bytes = match ctx.read_bytes(addr, (dim * 8) as i32) {{
        Some(b) if b.len() == dim * 8 => b,
        _ => return -1,
    }};
    let mut x = vec![0f64; dim];
    for i in 0..dim {{
        x[i] = f64::from_le_bytes(bytes[8 * i..8 * i + 8].try_into().unwrap());
    }}
    let (fp, pp) = {stack}.with(|st| st.borrow().last().copied().unwrap_or((0, 0)));
    let val = if fp != 0 {{
        // SAFETY: fp is the app's integrand; C ABI double(double*, size_t, void*).
        let f: extern "C" fn(*const f64, usize, *mut c_void) -> f64 =
            unsafe {{ core::mem::transmute(fp) }};
        f(x.as_ptr(), dim, pp as *mut c_void)
    }} else {{ 0.0 }};
    ctx.write_bytes(addr + (dim * 8) as i32, &val.to_le_bytes()); // value into scratch[dim]
    0
}}
'''
    else:
        sys.exit(f"ERROR: unknown vector handler_shape {shape!r} for {carrier}")
    return (f"// --- @generated vector callback infra for {carrier} (shape: {shape}) ---\n"
            + guard + "\n" + body)

def callback_vector_infra_rust():
    """Shared store for VECTOR-callback families, emitted ONCE when any vector family exists:
    driver token -> (RHS fn addr, params addr, dimension). Bound at `alloc`, replayed around each
    `apply`/`reset` (via <Carrier>Guard::from_parts), dropped at `free`. Mirrors ode.rs ODE_FNS."""
    return ('// --- @generated vector-callback binding store (shared by ODE driver family) ---\n'
            'static CALLBACK_VECTOR_FNS: OnceLock<Mutex<HashMap<u64, (usize, usize, usize)>>> = OnceLock::new();\n'
            'fn callback_vector_fns() -> &\'static Mutex<HashMap<u64, (usize, usize, usize)>> {\n'
            '    CALLBACK_VECTOR_FNS.get_or_init(|| Mutex::new(HashMap::new()))\n'
            '}\n')

def callback_infra_c(carrier, spec):
    """Shared C infra for one carrier, emitted ONCE: the carrier typedef and the exported
    trampoline. Exported (not static) so fpcast/apply_GOT_relocs gives it a $fpcast_emu$
    thunk — the raw funcref's type would otherwise be rejected by the guest's call_indirect."""
    if spec.get("kind") == "vector":
        return callback_vector_infra_c(carrier, spec)
    if spec.get("kind") == "fdf":
        return callback_fdf_infra_c(carrier, spec)
    if spec.get("kind") == "vhandle":
        return callback_vhandle_infra_c(carrier, spec)
    tag, slot, tramp = spec["struct_tag"], spec["slot"], spec["trampoline"]
    return f'''// --- @generated callback infra for {carrier} ---
#include <stdint.h>
extern int __lind_upcall(int slot, int a0, int a1, int a2);
struct {tag} {{ double (*function)(double x, void *params); void *params; }};
typedef struct {tag} {carrier};
__attribute__((export_name("{tramp}")))
double {tramp}(double x, void *params) {{
    (void)params;
    double io = x;                                  // scratch on the guest stack
    __lind_upcall({slot}, (int)(intptr_t)&io, 0, 0);
    return io;                                       // host wrote f(x) back into io
}}
'''

def callback_vector_infra_c(carrier, spec):
    """Shared C infra for a VECTOR carrier: the carrier struct + the exported vector trampoline.
    `handler_shape` picks the ABI (ode: vec-in/vec-out with a jacobian slot; monte: vec-in/scalar-out).
    Exported (not static) for the same fpcast reason as the scalar trampoline above."""
    tag, slot, tramp = spec["struct_tag"], spec["slot"], spec["trampoline"]
    shape = spec.get("handler_shape", "ode")
    if shape == "ode":
        return f'''// --- @generated vector callback infra for {carrier} (shape: ode) ---
#include <stddef.h>
struct {tag} {{
    int (*function)(double t, const double y[], double dydt[], void *params);
    int (*jacobian)(double t, const double y[], double *dfdy, double dfdt[], void *params);
    size_t dimension;
    void *params;
}};
typedef struct {tag} {carrier};
__attribute__((export_name("{tramp}")))
int {tramp}(double t, const double y[], double dydt[], void *params) {{
    size_t dim = (size_t)(intptr_t)params;              // stashed at driver creation
    double io[1 + 2 * dim];                             // [ t | y[0..dim) | dydt[0..dim) ]
    io[0] = t;
    for (size_t i = 0; i < dim; i++) io[1 + i] = y[i];
    int st = __lind_upcall({slot}, (int)(intptr_t)io, (int)dim, 0);
    for (size_t i = 0; i < dim; i++) dydt[i] = io[1 + dim + i];
    return st;
}}
'''
    elif shape == "monte":
        return f'''// --- @generated vector callback infra for {carrier} (shape: monte) ---
#include <stddef.h>
struct {tag} {{ double (*f)(double *x, size_t dim, void *params); size_t dim; void *params; }};
typedef struct {tag} {carrier};
__attribute__((export_name("{tramp}")))
double {tramp}(double *x, size_t dim, void *params) {{
    (void)params;                                       // dim comes from GSL via the arg
    double io[dim + 1];                                 // [ x[0..dim) | value ]
    for (size_t i = 0; i < dim; i++) io[i] = x[i];
    __lind_upcall({slot}, (int)(intptr_t)io, (int)dim, 0);
    return io[dim];                                     // host wrote f(x) into io[dim]
}}
'''
    else:
        sys.exit(f"ERROR: unknown vector handler_shape {shape!r} for {carrier}")

def emit_callback_fn(name, rec, cb_list, blen=None):
    """Per-function callback wrapper: Rust stub (reads the carrier, pushes it active via the
    RAII guard, calls the guest export WITHOUT the carrier) + C forwarder (builds the carrier
    around the trampoline and calls the real gsl fn WITH it). `blen` carries config buf_len
    overrides (buffer arg index -> count arg index) for buffers the inference couldn't size
    (e.g. qagp's break-point array)."""
    blen = blen or {}
    if len(cb_list) != 1:
        raise Skip("multiple callback args unsupported in this phase")
    ci, ca = cb_list[0]
    carrier = ca["carrier"]
    spec = CALLBACKS.get(carrier)
    if not spec:
        raise Skip(f"no callback spec for carrier {carrier!r}")
    lifetime = CB_LIFETIME.get(name, "oneshot")
    if lifetime not in ("oneshot", "stored"):
        raise Skip(f"callback lifetime {lifetime!r} unsupported")
    stored = (lifetime == "stored")
    sig = spec.get("signature", {})
    if not (sig.get("ret") == "double" and sig.get("params") == ["double", "void*"]):
        raise Skip(f"callback signature {sig} unsupported in this phase")
    s, g = carrier_rust_struct(carrier), carrier_rust_struct(carrier) + "Guard"
    # stored `set` records the integrand against the consumer handle (map key = the handle arg),
    # so later iterate()s can replay it; the C forwarder must hand GSL a STATIC carrier it keeps.
    key_arg = STORED_SET.get(name, (None, 0))[1] if stored else None
    static_name = f"g_{MOD}_{carrier}" if stored else None
    args = rec.get("args", []) or []
    rust_params, c_real_params, exprs, preludes, postludes, call_real, cb_prelude = [], [], [], [], [], [], []
    for i, a in enumerate(args):
        pn = f"a{i}"
        if i == ci:
            rust_params.append(f"{pn}: *const {s}")
            if stored:
                cb_prelude = [
                    f"let (fp, pp) = unsafe {{ ((*{pn}).function, (*{pn}).params) }};",
                    f"callback_stored_fns().lock().unwrap().insert(a{key_arg} as u64, (fp, pp));",
                    f"let _g = {g}::from_parts(fp, pp);",
                ]
                call_real.append(f"&{static_name}")
            else:
                cb_prelude = [f"let _g = {g}::new({pn});"]
                call_real.append("&F")
            c_real_params.append(f"const {carrier} * {pn}")
            continue
        e = encode_arg(a, pn, name.endswith("_free"), len_override=blen.get(str(i)))
        rust_params.append(e.rust_param); c_real_params.append(e.c_param)
        preludes += e.prelude; postludes += e.postlude; exprs.append(e.expr)
        call_real.append(pn)
    preludes = cb_prelude + preludes
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, postludes, final_expr)
    cret = c_ret_spelling(rec)
    proto = ", ".join(c_real_params) or "void"
    fwd_params = ", ".join(cp for j, cp in enumerate(c_real_params) if j != ci) or "void"
    ret_kw = "" if cret == "void" else "return "
    if stored:
        STORED_STATICS[carrier] = static_name
        mk_carrier = ""                                   # GSL keeps &static_name across iterate()s
    else:
        mk_carrier = f"    {carrier} F = {{ {spec['trampoline']}, 0 }};\n"
    shim_fn = (f"extern {cret} {name}({proto});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({fwd_params}) {{\n"
               f"{mk_carrier}"
               f"    {ret_kw}{name}({', '.join(call_real)});\n"
               "}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_stored_iterate(name, rec):
    """A STORED-family `_iterate` (no callback arg of its own): look up the integrand bound at
    `_set` (keyed by the handle token), push it active for this one guest call via the carrier
    guard, then forward normally. The C side is a plain pass-through — GSL already holds the
    static carrier installed at set()."""
    fam, ka = STORED_ITER[name]
    carrier = fam["carrier"]
    g = carrier_rust_struct(carrier) + "Guard"
    rust_params, c_params, preludes, exprs, postludes = [], [], [], [], []
    for i, a in enumerate(rec.get("args", []) or []):
        e = encode_arg(a, f"a{i}", False)
        rust_params.append(e.rust_param); c_params.append(e.c_param)
        preludes += e.prelude; postludes += e.postlude; exprs.append(e.expr)
    preludes = [
        f"let (fp, pp) = callback_stored_fns().lock().unwrap().get(&(a{ka} as u64)).copied().unwrap_or((0, 0));",
        f"let _g = {g}::from_parts(fp, pp);",
    ] + preludes
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, postludes, final_expr)
    cret = c_ret_spelling(rec)
    cparms = ", ".join(c_params) or "void"
    call_args = ", ".join(f"a{i}" for i in range(len(c_params)))
    ret_kw = "" if cret == "void" else "return "
    shim_fn = (f"extern {cret} {name}({cparms});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({cparms}) {{ {ret_kw}{name}({call_args}); }}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def _passthru_shim(name, c_params):
    """A plain guest forwarder: declare the real gsl prototype and call it 1:1. Used by the
    vector-family apply/free wrappers, whose C side holds no callback logic (the carrier was
    installed in-guest at alloc; the binding is replayed host-side)."""
    cparms = ", ".join(c_params) or "void"
    call_args = ", ".join(cp.rsplit(None, 1)[-1].lstrip("*").rstrip("[]") for cp in c_params)
    return (f"extern int {name}({cparms});\n"
            f'__attribute__((export_name("lind_{name}")))\n'
            f"int lind_{name}({cparms}) {{ return {name}({call_args}); }}")

def emit_fdf_set(name, rec):
    """FDF stored `set`: read (f,df,fdf,params) from the passed 3-callback carrier, bind them to the
    solver token in the fdf store, push active via the fdf guard, and hand GSL a STATIC carrier whose
    three fields are the shared trampolines (GSL keeps &carrier and re-reads it across iterate())."""
    fam, key_arg = FDF_SET[name]
    carrier = fam["carrier"]; spec = CALLBACKS[carrier]
    g = carrier_rust_struct(carrier) + "Guard"
    fld = spec["fields"]
    fi, dfi, fdfi, pi = fld["f"] // 8, fld["df"] // 8, fld["fdf"] // 8, fld["params"] // 8
    static_name = f"g_{MOD}_{carrier}"
    args = rec.get("args", []) or []
    ci = next(i for i, a in enumerate(args) if a.get("kind") == "callback")
    rust_params, c_real_params, exprs, preludes, postludes, call_real = [], [], [], [], [], []
    for i, a in enumerate(args):
        pn = f"a{i}"
        if i == ci:
            rust_params.append(f"{pn}: *const c_void")
            preludes += [
                f"let base = {pn} as *const usize;",
                f"let (ff, df, fdf, pp) = unsafe {{ (*base.add({fi}), *base.add({dfi}), *base.add({fdfi}), *base.add({pi})) }};",
                f"callback_fdf_fns().lock().unwrap().insert(a{key_arg} as u64, (ff, df, fdf, pp));",
                f"let _g = {g}::from_parts(ff, df, fdf, pp);",
            ]
            c_real_params.append(f"const {carrier} * {pn}")
            call_real.append(f"&{static_name}")
            continue
        e = encode_arg(a, pn, False)
        rust_params.append(e.rust_param); c_real_params.append(e.c_param)
        preludes += e.prelude; postludes += e.postlude; exprs.append(e.expr)
        call_real.append(pn)
    STORED_STATICS[carrier] = static_name
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, postludes, final_expr)
    cret = c_ret_spelling(rec)
    proto = ", ".join(c_real_params) or "void"
    fwd_params = ", ".join(cp for j, cp in enumerate(c_real_params) if j != ci) or "void"
    ret_kw = "" if cret == "void" else "return "
    shim_fn = (f"extern {cret} {name}({proto});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({fwd_params}) {{\n    {ret_kw}{name}({', '.join(call_real)});\n}}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_fdf_iterate(name, rec):
    """An FDF stored `_iterate`: look up (f,df,fdf,params) bound at set() (keyed by the solver token),
    push active via the fdf guard for this one call, then forward normally (plain C pass-through)."""
    fam, ka = FDF_ITER[name]
    carrier = fam["carrier"]; g = carrier_rust_struct(carrier) + "Guard"
    rust_params, c_params, preludes, exprs, postludes = [], [], [], [], []
    for i, a in enumerate(rec.get("args", []) or []):
        e = encode_arg(a, f"a{i}", False)
        rust_params.append(e.rust_param); c_params.append(e.c_param)
        preludes += e.prelude; postludes += e.postlude; exprs.append(e.expr)
    preludes = [
        f"let (ff, df, fdf, pp) = callback_fdf_fns().lock().unwrap().get(&(a{ka} as u64)).copied().unwrap_or((0, 0, 0, 0));",
        f"let _g = {g}::from_parts(ff, df, fdf, pp);",
    ] + preludes
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, postludes, final_expr)
    cret = c_ret_spelling(rec)
    cparms = ", ".join(c_params) or "void"
    call_args = ", ".join(f"a{i}" for i in range(len(c_params)))
    ret_kw = "" if cret == "void" else "return "
    shim_fn = (f"extern {cret} {name}({cparms});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({cparms}) {{ {ret_kw}{name}({call_args}); }}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_vhandle_set(name, rec):
    """VHANDLE stored `set`: read (f, n, params) from the app's gsl_multiroot_function (a HOST 64-bit
    struct {f@0, n@8, params@16}), bind (f, params, n) to the solver token, push active via the guard,
    and hand GSL a carrier the SHIM mallocs — {trampoline, n, (void*)n} — which outlives the solver
    (GSL keeps &carrier across iterate()). The carrier arg is replaced by `n` in the lind signature."""
    fam, key_arg = VHANDLE_SET[name]
    carrier = fam["carrier"]; spec = CALLBACKS[carrier]
    if spec.get("handler_shape") == "multifit_fdf":
        return emit_vhandle_multifit_set(name, rec)
    if spec.get("handler_shape") in ("multiroot_fdf", "multimin_fdf"):
        return emit_vhandle_fdf_set(name, rec)
    g = carrier_rust_struct(carrier) + "Guard"
    fld = spec["host_fields"]
    fi, ni, pi = fld["f"] // 8, fld["n"] // 8, fld["params"] // 8
    args = rec.get("args", []) or []
    ci = next(i for i, a in enumerate(args) if a.get("kind") == "callback")
    rust_params, c_real_params, exprs, preludes, call_real = [], [], [], [], []
    for i, a in enumerate(args):
        pn = f"a{i}"
        if i == ci:
            rust_params.append(f"{pn}: *const c_void")
            preludes += [
                f"let base = {pn} as *const usize;",
                f"let (fp, n, pp) = unsafe {{ (*base.add({fi}), *base.add({ni}), *base.add({pi})) }};",
                f"callback_vhandle_fns().lock().unwrap().insert(a{key_arg} as u64, (fp, pp, n));",
                f"let _g = {g}::from_parts(fp, pp, n);",
            ]
            c_real_params.append(f"const {carrier} * {pn}")   # real proto: carrier pointer
            exprs.append("Arg::USize(n)")                       # lind receives n in the carrier's place
            call_real.append("F")
            continue
        e = encode_arg(a, pn, False)
        rust_params.append(e.rust_param); c_real_params.append(e.c_param)
        preludes += e.prelude; exprs.append(e.expr)
        call_real.append(pn)
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, [], final_expr)
    cret = c_ret_spelling(rec)
    proto = ", ".join(c_real_params) or "void"
    # lind signature: the carrier param becomes `size_t n`; others keep their real spelling.
    fwd_params = ", ".join((f"size_t {cp.rsplit(None, 1)[-1]}" if j == ci else cp)
                           for j, cp in enumerate(c_real_params))
    nparm = c_real_params[ci].rsplit(None, 1)[-1]   # the carrier param name (now size_t n)
    tr = spec["trampoline"]
    err = "" if cret == "void" else " -1"
    shim_fn = (f"extern {cret} {name}({proto});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({fwd_params}) {{\n"
               f"    {carrier} *F = malloc(sizeof *F);   // must outlive the solver (GSL keeps &F)\n"
               f"    if (!F) return{err};\n"
               f"    F->f = {tr};\n"
               f"    F->n = {nparm};\n"
               f"    F->params = (void *)(intptr_t){nparm};   // trampoline reads n from here\n"
               f"    {('' if cret == 'void' else 'return ')}{name}({', '.join(call_real)});\n"
               "}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_vhandle_iterate(name, rec):
    """A VHANDLE stored `_iterate`: look up (f, params, n) bound at set() (keyed by the solver token),
    push active via the guard for this one call, then forward normally (plain C pass-through)."""
    fam, ka = VHANDLE_ITER[name]
    carrier = fam["carrier"]; g = carrier_rust_struct(carrier) + "Guard"
    if CALLBACKS[carrier].get("handler_shape") == "multifit_fdf":
        return emit_vhandle_multifit_iterate(name, rec)
    if CALLBACKS[carrier].get("handler_shape") in ("multiroot_fdf", "multimin_fdf"):
        return emit_vhandle_fdf_iterate(name, rec)
    rust_params, c_params, preludes, exprs = [], [], [], []
    for i, a in enumerate(rec.get("args", []) or []):
        e = encode_arg(a, f"a{i}", False)
        rust_params.append(e.rust_param); c_params.append(e.c_param)
        preludes += e.prelude; exprs.append(e.expr)
    preludes = [
        f"let (fp, pp, n) = callback_vhandle_fns().lock().unwrap().get(&(a{ka} as u64)).copied().unwrap_or((0, 0, 0));",
        f"let _g = {g}::from_parts(fp, pp, n);",
    ] + preludes
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, [], final_expr)
    cret = c_ret_spelling(rec)
    cparms = ", ".join(c_params) or "void"
    call_args = ", ".join(f"a{i}" for i in range(len(c_params)))
    ret_kw = "" if cret == "void" else "return "
    shim_fn = (f"extern {cret} {name}({cparms});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({cparms}) {{ {ret_kw}{name}({call_args}); }}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_vhandle_fdf_set(name, rec):
    """VHANDLE-FDF stored `set`: read (f,df,fdf,n,params) from the app's gsl_multiroot_function_fdf (HOST
    struct {f@0,df@8,fdf@16,n@24,params@32}), bind the 5-tuple to the solver token, push the guard, and
    hand GSL a carrier the shim mallocs = {f_tramp, df_tramp, fdf_tramp, n, 0}. Carrier arg -> `n`."""
    fam, key_arg = VHANDLE_SET[name]
    carrier = fam["carrier"]; spec = CALLBACKS[carrier]
    g = carrier_rust_struct(carrier) + "Guard"
    fld = spec["host_fields"]
    fi, dfi, fdfi, ni, pi = fld["f"] // 8, fld["df"] // 8, fld["fdf"] // 8, fld["n"] // 8, fld["params"] // 8
    tr = spec["trampolines"]
    args = rec.get("args", []) or []
    ci = next(i for i, a in enumerate(args) if a.get("kind") == "callback")
    rust_params, c_real_params, exprs, preludes, call_real = [], [], [], [], []
    for i, a in enumerate(args):
        pn = f"a{i}"
        if i == ci:
            rust_params.append(f"{pn}: *const c_void")
            preludes += [
                f"let base = {pn} as *const usize;",
                f"let (ff, df, fdf, n, pp) = unsafe {{ (*base.add({fi}), *base.add({dfi}), *base.add({fdfi}), *base.add({ni}), *base.add({pi})) }};",
                f"callback_vhandle_fdf_fns().lock().unwrap().insert(a{key_arg} as u64, (ff, df, fdf, pp, n));",
                f"let _g = {g}::from_parts(ff, df, fdf, pp, n);",
            ]
            c_real_params.append(f"const {carrier} * {pn}")
            exprs.append("Arg::USize(n)")
            call_real.append("F")
            continue
        e = encode_arg(a, pn, False)
        rust_params.append(e.rust_param); c_real_params.append(e.c_param)
        preludes += e.prelude; exprs.append(e.expr)
        call_real.append(pn)
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, [], final_expr)
    cret = c_ret_spelling(rec)
    proto = ", ".join(c_real_params) or "void"
    fwd_params = ", ".join((f"size_t {cp.rsplit(None, 1)[-1]}" if j == ci else cp)
                           for j, cp in enumerate(c_real_params))
    nparm = c_real_params[ci].rsplit(None, 1)[-1]
    err = "" if cret == "void" else " -1"
    shim_fn = (f"extern {cret} {name}({proto});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({fwd_params}) {{\n"
               f"    {carrier} *F = malloc(sizeof *F);   // must outlive the solver (GSL keeps &F)\n"
               f"    if (!F) return{err};\n"
               f"    F->f = {tr['f']};\n"
               f"    F->df = {tr['df']};\n"
               f"    F->fdf = {tr['fdf']};\n"
               f"    F->n = {nparm};\n"
               f"    F->params = 0;\n"
               f"    {('' if cret == 'void' else 'return ')}{name}({', '.join(call_real)});\n"
               "}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_vhandle_fdf_iterate(name, rec):
    """A VHANDLE-FDF stored `_iterate`: look up the 5-tuple bound at set(), push the guard, pass through."""
    fam, ka = VHANDLE_ITER[name]
    carrier = fam["carrier"]; g = carrier_rust_struct(carrier) + "Guard"
    rust_params, c_params, preludes, exprs = [], [], [], []
    for i, a in enumerate(rec.get("args", []) or []):
        e = encode_arg(a, f"a{i}", False)
        rust_params.append(e.rust_param); c_params.append(e.c_param)
        preludes += e.prelude; exprs.append(e.expr)
    preludes = [
        f"let (ff, df, fdf, pp, n) = callback_vhandle_fdf_fns().lock().unwrap().get(&(a{ka} as u64)).copied().unwrap_or((0, 0, 0, 0, 0));",
        f"let _g = {g}::from_parts(ff, df, fdf, pp, n);",
    ] + preludes
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, [], final_expr)
    cret = c_ret_spelling(rec)
    cparms = ", ".join(c_params) or "void"
    call_args = ", ".join(f"a{i}" for i in range(len(c_params)))
    ret_kw = "" if cret == "void" else "return "
    shim_fn = (f"extern {cret} {name}({cparms});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({cparms}) {{ {ret_kw}{name}({call_args}); }}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_vhandle_multifit_set(name, rec):
    """multifit stored `set`: read (f,df,fdf,n,p,params) from the app's gsl_multifit_function_fdf (HOST
    struct {f@0,df@8,fdf@16,n@24,p@32,params@40}), bind the 6-tuple, and hand GSL a carrier the shim
    mallocs = {f,df,fdf,n,p,0,0,0}. The carrier arg is replaced by TWO scalars `n, p` (both needed to
    size the carrier)."""
    fam, key_arg = VHANDLE_SET[name]
    carrier = fam["carrier"]; spec = CALLBACKS[carrier]
    g = carrier_rust_struct(carrier) + "Guard"
    fld = spec["host_fields"]
    fi, dfi, fdfi, ni, pi, pai = (fld["f"] // 8, fld["df"] // 8, fld["fdf"] // 8,
                                  fld["n"] // 8, fld["p"] // 8, fld["params"] // 8)
    tr = spec["trampolines"]
    args = rec.get("args", []) or []
    ci = next(i for i, a in enumerate(args) if a.get("kind") == "callback")
    rust_params, c_real_params, exprs, preludes, call_real = [], [], [], [], []
    for i, a in enumerate(args):
        pn = f"a{i}"
        if i == ci:
            rust_params.append(f"{pn}: *const c_void")
            preludes += [
                f"let base = {pn} as *const usize;",
                f"let (ff, df, fdf, n, p, pp) = unsafe {{ (*base.add({fi}), *base.add({dfi}), *base.add({fdfi}), *base.add({ni}), *base.add({pi}), *base.add({pai})) }};",
                f"callback_vhandle_multifit_fns().lock().unwrap().insert(a{key_arg} as u64, (ff, df, fdf, pp, n, p));",
                f"let _g = {g}::from_parts(ff, df, fdf, pp, n, p);",
            ]
            c_real_params.append(f"const {carrier} * {pn}")
            exprs.append("Arg::USize(n)")
            exprs.append("Arg::USize(p)")
            call_real.append("F")
            continue
        e = encode_arg(a, pn, False)
        rust_params.append(e.rust_param); c_real_params.append(e.c_param)
        preludes += e.prelude; exprs.append(e.expr)
        call_real.append(pn)
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, [], final_expr)
    cret = c_ret_spelling(rec)
    proto = ", ".join(c_real_params) or "void"
    fwd_params = ", ".join((f"size_t n, size_t p" if j == ci else cp) for j, cp in enumerate(c_real_params))
    err = "" if cret == "void" else " -1"
    shim_fn = (f"extern {cret} {name}({proto});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({fwd_params}) {{\n"
               f"    {carrier} *F = malloc(sizeof *F);   // must outlive the solver (GSL keeps &F)\n"
               f"    if (!F) return{err};\n"
               f"    F->f = {tr['f']};\n"
               f"    F->df = {tr['df']};\n"
               f"    F->fdf = {tr['fdf']};\n"
               f"    F->n = n;\n"
               f"    F->p = p;\n"
               f"    F->params = 0;\n"
               f"    F->nevalf = 0;\n"
               f"    F->nevaldf = 0;\n"
               f"    {('' if cret == 'void' else 'return ')}{name}({', '.join(call_real)});\n"
               "}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_vhandle_multifit_iterate(name, rec):
    """A multifit stored `_iterate`: look up the 6-tuple bound at set(), push the guard, pass through."""
    fam, ka = VHANDLE_ITER[name]
    carrier = fam["carrier"]; g = carrier_rust_struct(carrier) + "Guard"
    rust_params, c_params, preludes, exprs = [], [], [], []
    for i, a in enumerate(rec.get("args", []) or []):
        e = encode_arg(a, f"a{i}", False)
        rust_params.append(e.rust_param); c_params.append(e.c_param)
        preludes += e.prelude; exprs.append(e.expr)
    preludes = [
        f"let (ff, df, fdf, pp, n, p) = callback_vhandle_multifit_fns().lock().unwrap().get(&(a{ka} as u64)).copied().unwrap_or((0, 0, 0, 0, 0, 0));",
        f"let _g = {g}::from_parts(ff, df, fdf, pp, n, p);",
    ] + preludes
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, [], final_expr)
    cret = c_ret_spelling(rec)
    cparms = ", ".join(c_params) or "void"
    call_args = ", ".join(f"a{i}" for i in range(len(c_params)))
    ret_kw = "" if cret == "void" else "return "
    shim_fn = (f"extern {cret} {name}({cparms});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({cparms}) {{ {ret_kw}{name}({call_args}); }}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_vector_family(name, rec, spec, carrier):
    """Vector-callback family wrapper (Phase 4): the app's system struct carries a native RHS
    bound to the driver token at `alloc`; `apply` replays it (guard + dim-sized in/out vector).
    Mirrors the hand ode.rs. `reset` is a plain handle call (normal emit_fn path)."""
    g = carrier_rust_struct(carrier) + "Guard"
    hc = spec["handle_class"]; cls = class_const(hc); key = spec.get("key_arg", 0)
    CARRIERS_USED.add(carrier)

    # --- alloc: read the system (fn/params/dim) host-side, bind to the driver token, and ask the
    # guest to build the carrier (dim stashed in params so the trampoline knows the vector width).
    if name == spec["alloc"]["name"]:
        a = spec["alloc"]; sysr = spec["system_rust"]
        descs = a["descriptors"]; n = len(descs)
        trail = a.get("trailing", [])
        statics = "\n".join(f"#[unsafe(no_mangle)] pub static {d}: usize = {i};"
                            for i, d in enumerate(descs, 1))
        rs_params = [f"sys: *const {sysr}", "step_type: *const c_void"] + \
                    [f"{t['name']}: {t['rust']}" for t in trail]
        wire = ", ".join(["Arg::I32(idx as i32)", "Arg::USize(dim)"] +
                         [WIRE[t["wire"]](t["name"]) for t in trail])
        rust_fn = (
            f"#[repr(C)]\n"
            f"struct {sysr} {{ function: usize, jacobian: usize, dimension: usize, params: usize }}\n\n"
            f"// library-owned stepper descriptors — value is the index resolved in the shim.\n"
            f"{statics}\n\n"
            f"#[unsafe(no_mangle)]\n"
            f'pub extern "C" fn {name}({", ".join(rs_params)}) -> *mut c_void {{\n'
            f"    let (fp, pp, dim) = unsafe {{ ((*sys).function, (*sys).params, (*sys).dimension) }};\n"
            f"    let idx = step_type as usize as i64;\n"
            f'    let driver = call_handle("lind_{name}", &mut [{wire}], {cls});\n'
            f"    callback_vector_fns().lock().unwrap().insert(driver, (fp, pp, dim));\n"
            f"    driver as *mut c_void\n"
            f"}}")
        enum_td = a["enum_typedef"]; enum_tag = a["enum_tag"]
        drv_td = spec["handle_typedef"]; drv_tag = spec["handle_struct_tag"]
        tramp = CALLBACKS[carrier]["trampoline"]
        trail_cp = "".join(f", {t['c']} {t['name']}" for t in trail)
        trail_nm = "".join(f", {t['name']}" for t in trail)
        externs = "\n".join(f"extern const {enum_td} *{d};" for d in descs)
        tbl = ", ".join(["0"] + descs)
        shim_fn = (
            f"#include <stdlib.h>\n"
            f"typedef struct {enum_tag} {enum_td};\n"
            f"typedef struct {drv_tag} {drv_td};\n"
            f"{externs}\n"
            f"extern {drv_td} *{name}(const {carrier} *sys, const {enum_td} *T{trail_cp});\n"
            f'__attribute__((export_name("lind_{name}")))\n'
            f"{drv_td} *lind_{name}(int type_idx, size_t dim{trail_cp}) {{\n"
            f"    const {enum_td} *tbl[] = {{ {tbl} }};\n"
            f"    if (type_idx < 1 || type_idx > {n}) return 0;\n"
            f"    {carrier} *sys = malloc(sizeof *sys);\n"
            f"    if (!sys) return 0;\n"
            f"    sys->function = {tramp};\n"
            f"    sys->jacobian = 0;\n"
            f"    sys->dimension = dim;\n"
            f"    sys->params = (void *)(intptr_t)dim;\n"
            f"    return {name}(sys, tbl[type_idx]{trail_nm});\n"
            f"}}")
        return rust_fn, shim_fn

    # --- apply: look up the binding, push it active, forward with a dim-sized in/out vector.
    if name in spec.get("apply", {}):
        layout = spec["apply"][name]["layout"]
        rs_params, c_params, args, pre, post = [], [], [], [], []
        pre.append(f"let (fp, pp, dim) = callback_vector_fns().lock().unwrap()"
                   f".get(&(d as u64)).copied().unwrap_or((0, 0, 0));")
        pre.append(f"let _g = {g}::from_parts(fp, pp);")
        for ent in layout:
            role, nm = ent["role"], ent.get("name", "d")
            if role == "handle":
                rs_params.append("d: *mut c_void"); c_params.append(f"{spec['handle_typedef']} *d")
                args.append(f"Arg::Handle {{ class: {cls}, token: d as u64, release: false }}")
            elif role == "inout_scalar":
                rs_params.append(f"{nm}: {ent['rust']}"); c_params.append(f"{ent['c']} {nm}")
                pre.append(f"let mut {nm}_o = unsafe {{ (*{nm}).to_le_bytes() }};")
                args.append(f"Arg::InOut {{ dst: &mut {nm}_o, len: OutLen::Cap }}")
                post.append(f"unsafe {{ *{nm} = f64::from_le_bytes({nm}_o); }}")
            elif role == "scalar":
                rs_params.append(f"{nm}: {ent['rust']}"); c_params.append(f"{ent['c']} {nm}")
                args.append(WIRE[ent["wire"]](nm))
            elif role == "count":
                rs_params.append(f"{nm}: {ent['rust']}"); c_params.append(f"{ent['c']} {nm}")
                args.append(f"Arg::I32({nm} as u32 as i32)")
            elif role == "vector":
                rs_params.append(f"{nm}: {ent['rust']}"); c_params.append(f"{ent['c']} {nm}[]")
                pre.append(f"let {nm}_b = unsafe {{ core::slice::from_raw_parts_mut({nm} as *mut u8, dim * 8) }};")
                args.append(f"Arg::InOut {{ dst: {nm}_b, len: OutLen::Cap }}")
            else:
                raise Skip(f"vector apply role {role!r} unsupported")
        body = "\n".join("    " + p for p in pre)
        body += f'\n    let r = call("lind_{name}", &mut [{", ".join(args)}]);\n'
        body += "".join("    " + p + "\n" for p in post)
        body += "    r as c_int"
        rust_fn = ("#[unsafe(no_mangle)]\n"
                   f'pub extern "C" fn {name}({", ".join(rs_params)}) -> c_int {{\n{body}\n}}')
        return rust_fn, _passthru_shim(name, c_params)

    # --- free: drop the binding, then release the handle.
    if name == spec.get("free"):
        rust_fn = ("#[unsafe(no_mangle)]\n"
                   f'pub extern "C" fn {name}(d: *mut c_void) {{\n'
                   f"    callback_vector_fns().lock().unwrap().remove(&(d as u64));\n"
                   f'    let _ = call("lind_{name}", &mut [Arg::Handle {{ class: {cls}, token: d as u64, release: true }}]);\n'
                   f"}}")
        shim_fn = (f"extern void {name}({spec['handle_typedef']} *d);\n"
                   f'__attribute__((export_name("lind_{name}")))\n'
                   f"void lind_{name}({spec['handle_typedef']} *d) {{ {name}(d); }}")
        return rust_fn, shim_fn

    raise Skip(f"vector family role for {name!r} not recognized")

def emit_vector_oneshot_fn(name, rec, blen=None):
    """A consumer that takes a VECTOR carrier ONESHOT (Monte integrate): read (fn,params) from the
    passed carrier, push active via the vector guard for this one call, encode the remaining args
    normally, and have the C forwarder build the guest carrier around the trampoline (with dim).
    The carrier arg is the inferred `callback` arg; dim_arg names the dimension (guest carrier .dim
    + x-buffer length). No binding map — the carrier lives only for this call."""
    blen = blen or {}
    meta = CB_VECTOR_ONESHOT[name]
    carrier = meta["carrier"]; dim_arg = meta["dim_arg"]
    spec = CALLBACKS[carrier]
    g = carrier_rust_struct(carrier) + "Guard"
    fld = spec["fields"]; fn_idx = fld["function"] // 8; pp_idx = fld["params"] // 8
    args = rec.get("args", []) or []
    ci = next(i for i, a in enumerate(args) if a.get("kind") == "callback")
    rust_params, c_real_params, exprs, preludes, postludes, call_real = [], [], [], [], [], []
    for i, a in enumerate(args):
        pn = f"a{i}"
        if i == ci:
            rust_params.append(f"{pn}: *const c_void")
            preludes += [
                f"let (fp, pp) = unsafe {{ (*({pn} as *const usize).add({fn_idx}), *({pn} as *const usize).add({pp_idx})) }};",
                f"let _g = {g}::from_parts(fp, pp);",
            ]
            c_real_params.append(f"const {carrier} * {pn}")
            call_real.append("&F")
            continue
        # default the x-buffer length to dim_arg when the inference couldn't size it
        lo = blen.get(str(i))
        if lo is None and a.get("kind") in ("ptr", "struct") and a.get("dir") in (None, "in") and i in (ci + 1, ci + 2):
            lo = dim_arg
        e = encode_arg(a, pn, False, len_override=lo)
        rust_params.append(e.rust_param); c_real_params.append(e.c_param)
        preludes += e.prelude; postludes += e.postlude; exprs.append(e.expr)
        call_real.append(pn)
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, "&mut [" + ", ".join(exprs) + "]", lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, postludes, final_expr)
    cret = c_ret_spelling(rec)
    proto = ", ".join(c_real_params) or "void"
    fwd_params = ", ".join(cp for j, cp in enumerate(c_real_params) if j != ci) or "void"
    ret_kw = "" if cret == "void" else "return "
    mk_carrier = f"    {carrier} F = {{ {spec['trampoline']}, a{dim_arg}, 0 }};\n"
    shim_fn = (f"extern {cret} {name}({proto});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({fwd_params}) {{\n"
               f"{mk_carrier}"
               f"    {ret_kw}{name}({', '.join(call_real)});\n"
               "}")
    CARRIERS_USED.add(carrier)
    return rust_fn, shim_fn

def emit_fn(name, rec, blen=None):
    blen = blen if blen is not None else {}   # {arg_index(str): count_arg_index(int)}
    if name in CB_VECTOR_ONESHOT:
        return emit_vector_oneshot_fn(name, rec, blen)
    if name in FDF_SET:
        return emit_fdf_set(name, rec)
    if name in VHANDLE_SET:
        return emit_vhandle_set(name, rec)
    cb = [(i, a) for i, a in enumerate(rec.get("args", []) or []) if a.get("kind") == "callback"]
    if cb:
        return emit_callback_fn(name, rec, cb, blen)
    if name in STORED_ITER:
        return emit_stored_iterate(name, rec)
    if name in FDF_ITER:
        return emit_fdf_iterate(name, rec)
    if name in VHANDLE_ITER:
        return emit_vhandle_iterate(name, rec)
    if name in VECTOR_ALLOC:
        return emit_vector_family(name, rec, *VECTOR_ALLOC[name])
    if name in VECTOR_APPLY:
        return emit_vector_family(name, rec, *VECTOR_APPLY[name])
    if name in VECTOR_FREE:
        return emit_vector_family(name, rec, *VECTOR_FREE[name])
    is_free = name.endswith("_free")
    rust_params, c_params, preludes, exprs, postludes = [], [], [], [], []
    for i, a in enumerate(rec.get("args", []) or []):
        e = encode_arg(a, f"a{i}", is_free, len_override=blen.get(str(i)))
        rust_params.append(e.rust_param); c_params.append(e.c_param)
        preludes += e.prelude; postludes += e.postlude; exprs.append(e.expr)
    # a STORED-family `_free` also drops the integrand binding before releasing the handle.
    if name in STORED_FREE:
        _, ka = STORED_FREE[name]
        preludes = [f"callback_stored_fns().lock().unwrap().remove(&(a{ka} as u64));"] + preludes
        CARRIERS_USED.add(STORED_FREE[name][0]["carrier"])
    if name in FDF_FREE:
        _, ka = FDF_FREE[name]
        preludes = [f"callback_fdf_fns().lock().unwrap().remove(&(a{ka} as u64));"] + preludes
        CARRIERS_USED.add(FDF_FREE[name][0]["carrier"])
    if name in VHANDLE_FREE:
        fam_vf, ka = VHANDLE_FREE[name]
        _hs = CALLBACKS[fam_vf["carrier"]].get("handler_shape")
        store = ("callback_vhandle_multifit_fns" if _hs == "multifit_fdf"
                 else "callback_vhandle_fdf_fns" if _hs in ("multiroot_fdf", "multimin_fdf")
                 else "callback_vhandle_fns")
        preludes = [f"{store}().lock().unwrap().remove(&(a{ka} as u64));"] + preludes
        CARRIERS_USED.add(fam_vf["carrier"])
    args_literal = "&mut [" + ", ".join(exprs) + "]"
    lind = "lind_" + name
    ret_arrow, call_stmt, final_expr = ret_pieces(rec, args_literal, lind)
    rust_fn = assemble_rust(name, ret_arrow, rust_params, preludes, call_stmt, postludes, final_expr)
    # C shim: real prototype + pass-through forwarder
    cret = c_ret_spelling(rec)
    cparms = ", ".join(c_params) or "void"
    call_args = ", ".join(f"a{i}" for i in range(len(c_params)))
    ret_kw = "" if cret == "void" else "return "
    shim_fn = (f"extern {cret} {name}({cparms});\n"
               f'__attribute__((export_name("{lind}")))\n'
               f"{cret} {lind}({cparms}) {{ {ret_kw}{name}({call_args}); }}")
    return rust_fn, shim_fn

WIRE = {  # config `wire` -> Arg expr builder (for type-pointer trailing args)
    "USize": lambda nm: f"Arg::USize({nm})",
    "I32":   lambda nm: f"Arg::I32({nm} as i32)",
    "U32":   lambda nm: f"Arg::I32({nm} as u32 as i32)",
    "F64":   lambda nm: f"Arg::F64({nm})",
    "F32":   lambda nm: f"Arg::F32({nm})",
}

def emit_type_pointer(tp):
    """type-pointer ctor: the descriptor param is replaced by an int idx; any trailing
    params (e.g. size_t n for gsl_spline_alloc) come from config `trailing_args` — NOT
    the inference, whose record for this ctor is force_local (the descriptor struct has
    fn pointers and can't be resolved), so it carries no arg list."""
    ctor = tp["ctor"]; descs = tp["descriptors"]; enum_ty = tp["enum_type"]; n = len(descs)
    trail = tp.get("trailing_args", [])
    for ta in trail:
        if ta["wire"] not in WIRE:
            sys.exit(f"ERROR: trailing_args wire {ta['wire']!r} for {ctor} not in {sorted(WIRE)}")
    # Rust
    rs_statics = "\n".join(f"#[unsafe(no_mangle)] pub static {d}: usize = {i};" for i, d in enumerate(descs, 1))
    rs_params = ["t: *const c_void"] + [f"{ta['name']}: {ta['rust']}" for ta in trail]
    rs_args = ", ".join(["Arg::I32(t as usize as i64 as i32)"]
                        + [WIRE[ta["wire"]](ta["name"]) for ta in trail])
    rs_alloc = ("#[unsafe(no_mangle)]\n"
                f"pub extern \"C\" fn {ctor}({', '.join(rs_params)}) -> *mut c_void {{\n"
                f'    call_handle("lind_{ctor}", &mut [{rs_args}], {class_const(HCLASS)}) as *mut c_void\n'
                "}")
    # Shim — declare the ctor's REAL full prototype (descriptor + trailing) so the import
    # type matches the preloaded libgsl's export.
    trail_cparams = [f"{ta['c']} {ta['name']}" for ta in trail]
    shim_externs = "\n".join(f"extern const struct {enum_ty} *{d};" for d in descs)
    tbl = ", ".join(["0"] + descs)
    sig = ", ".join(["int idx"] + trail_cparams)
    proto = ", ".join([f"const struct {enum_ty} * T"] + trail_cparams)
    call_rest = ", ".join(["tbl[idx]"] + [ta["name"] for ta in trail])
    shim_alloc = (f"extern struct {HCLASS} *{ctor}({proto});\n"
                  f'__attribute__((export_name("lind_{ctor}")))\n'
                  f"struct {HCLASS} *lind_{ctor}({sig}) {{\n"
                  f"    const struct {enum_ty} *tbl[] = {{ {tbl} }};\n"
                  f"    if (idx < 1 || idx > {n}) return 0;\n"
                  f"    return {ctor}({call_rest});\n"
                  "}")
    return rs_statics, rs_alloc, shim_externs, shim_alloc

# --- bulk mode: emit EVERY supported function not already defined --------------
def emit_all():
    ann = json.load(open(os.path.join(HERE, "gsl.annotations.json")))
    # complete the class-id map: keep pinned ids, assign the rest from a pool.
    nxt = max([cfg.get("next_class_id", 40)] + list(CLASS_IDS.values())) + 1
    for hc in sorted(ann.get("handle_types", {})):
        if hc not in CLASS_IDS:
            CLASS_IDS[hc] = nxt; nxt += 1
    # scan existing stub sources so we never duplicate a symbol or a CLASS_ const.
    srcdir = os.path.join(EX, "stub", "src")
    have_fn, have_cls = set(), set()
    for fn in os.listdir(srcdir):
        if fn.endswith(".rs") and fn != "all_generated.rs":
            t = open(os.path.join(srcdir, fn)).read()
            have_fn |= set(re.findall(r'pub extern "C" fn (gsl_[A-Za-z0-9_]+)', t))
            have_cls |= set(re.findall(r'const (CLASS_[A-Z0-9_]+)', t))
    # Also scan the C shim translation unit. This is the authoritative already-covered set:
    # every covered function (hand-written OR generated, macro-defined Rust stub OR explicit)
    # has exactly one `lind_gsl_<name>` definition reachable from gsl_lind_shim.c. Scanning it
    # catches cases the Rust regex misses — e.g. FFT, whose stub is macro-generated
    # (fft_mixed!) and whose shims live directly in gsl_lind_shim.c, not a generated .inc.c.
    shim_src = os.path.join(EX, "gsl_lind_shim.c")
    c_sources = [shim_src]
    if os.path.exists(shim_src):
        inc = open(shim_src).read()
        for rel in re.findall(r'#include\s+"(generated/[^"]+)"', inc):
            if os.path.basename(rel) == "all_shim.inc.c":
                continue
            c_sources.append(os.path.join(EX, rel))
    for cp in c_sources:
        if os.path.exists(cp):
            t = open(cp).read()
            have_fn |= set(re.findall(r'\blind_(gsl_[A-Za-z0-9_]+)\s*\(', t))

    def shape_category(rec):
        args = rec.get("args", []) or []
        if rec.get("ret", {}).get("kind") == "handle" or any(a.get("kind") == "handle" for a in args):
            return "handle"
        ptrs = [a for a in args if a.get("kind") in ("ptr", "struct")]
        if any(a.get("dir") in ("out", "inout") for a in ptrs):
            return "buffer-out"
        if ptrs:
            return "buffer-in"
        return "scalar"

    def mod_of(name):   # coarse GSL module key: gsl_sf_bessel_J0 -> gsl_sf, gsl_vector_add -> gsl_vector
        toks = name.split("_")
        return "_".join(toks[:2]) if len(toks) > 2 else name

    manifest = {"emitted": [], "skipped": []}
    rs_funcs, shim_funcs = [], []
    classes_used, skipped = set(), Counter()
    for name in sorted(records):
        rec = records[name]
        if name in have_fn:
            skipped["already-defined"] += 1
            manifest["skipped"].append({"name": name, "module": mod_of(name), "reason": "already-defined"}); continue
        if rec.get("decision") == "force_local":
            skipped["force_local (incl. type-pointer ctors)"] += 1
            manifest["skipped"].append({"name": name, "module": mod_of(name), "reason": "force_local"}); continue
        if rec.get("variadic"):
            skipped["variadic"] += 1
            manifest["skipped"].append({"name": name, "module": mod_of(name), "reason": "variadic"}); continue
        if any(a.get("kind") == "callback" for a in (rec.get("args") or [])):
            # Callbacks need shared per-carrier infra (trampoline + host upcall) emitted
            # exactly once; --all can't place that, so they go through the dedicated
            # per-module path (emit_config `callbacks`-aware module). Skip here.
            skipped["callback (emit via dedicated module)"] += 1
            manifest["skipped"].append({"name": name, "module": mod_of(name), "reason": "callback"}); continue
        try:
            rf, sf = emit_fn(name, rec, {})   # no buf_len in bulk — wrong lengths surface at test time
        except Skip as e:
            skipped[str(e)] += 1
            manifest["skipped"].append({"name": name, "module": mod_of(name), "reason": str(e)}); continue
        for a in rec.get("args", []) or []:
            if a.get("kind") == "handle": classes_used.add(a["handle_class"])
        if rec.get("ret", {}).get("kind") == "handle": classes_used.add(rec["ret"]["handle_class"])
        rs_funcs.append(rf); shim_funcs.append(sf)
        manifest["emitted"].append({"name": name, "module": mod_of(name),
                                    "category": shape_category(rec), "nargs": len(rec.get("args", []) or [])})

    for hc in sorted(classes_used):
        if hc not in CLASS_IDS: sys.exit(f"ERROR: no class id for {hc}")
    new_consts = "\n".join(f"const {class_const(hc)}: u32 = {CLASS_IDS[hc]};"
                           for hc in sorted(classes_used) if class_const(hc) not in have_cls)

    rs = ["// @generated by emit_stub_shim.py --all — do not edit. include!-d by stub/src/lib.rs.",
          "// Bulk emit of every mechanically-supported gsl_* not already defined by a hand/",
          "// per-module file. CLASS_ consts already defined elsewhere are referenced, not redefined.",
          new_consts, "", "\n\n".join(rs_funcs), ""]
    fwd = sorted(f"struct {hc};" for hc in classes_used)
    shim = ["// @generated by emit_stub_shim.py --all — do not edit. #included by gsl_lind_shim.c",
            "\n".join(fwd), "", "\n\n".join(shim_funcs), ""]
    rs_path = os.path.join(EX, "stub", "src", "all_generated.rs")
    shim_path = os.path.join(EX, "generated", "all_shim.inc.c")
    man_path = os.path.join(EX, "generated", "all_manifest.json")
    open(rs_path, "w").write("\n".join(rs))
    open(shim_path, "w").write("\n".join(shim))
    json.dump(manifest, open(man_path, "w"), indent=0)

    cat = Counter(e["category"] for e in manifest["emitted"])
    print(f"--all: emitted {len(rs_funcs)} functions ({len(classes_used)} handle classes, "
          f"{len([1 for hc in classes_used if class_const(hc) not in have_cls])} new CLASS_ consts)")
    print(f"  rust : {os.path.relpath(rs_path, ROOT)}")
    print(f"  shim : {os.path.relpath(shim_path, ROOT)}")
    print(f"  manifest : {os.path.relpath(man_path, ROOT)}  (per-fn module+category, for the coverage tally)")
    print(f"  emitted by shape category:")
    for c, n in cat.most_common():
        print(f"    {n:5d}  {c}")
    print(f"  skipped {sum(skipped.values())} — by reason:")
    for why, n in skipped.most_common():
        print(f"    {n:5d}  {why}")
    print("\nWire-in (once): add  include!(\"all_generated.rs\");  to stub/src/lib.rs")
    print("           and  #include \"generated/all_shim.inc.c\"  to gsl_lind_shim.c, then rebuild.")

def emit_callbacks_infra():
    """Emit the shared per-carrier callback infra ONCE, into dedicated units, so that any number
    of callback modules (integration, deriv, solvers, …) can reference it without each emitting
    its own copy (which would be duplicate symbols). Run this once; then emit the modules."""
    carriers = sorted(CALLBACKS)
    rs = ["// @generated by emit_stub_shim.py callbacks — do not edit. include!-d by stub/src/lib.rs",
          "// BEFORE the per-module *_generated.rs callback wrappers. Shared guest->host callback",
          "// infra (carrier struct + active stack + RAII guard + host upcall handler), emitted once",
          "// per carrier. lib()'s init MUST call register_callback_upcalls() before sandbox start.",
          ""]
    rs += [callback_infra_rust(c, CALLBACKS[c]) for c in carriers]
    if CB_STORED:
        rs.append(callback_stored_infra_rust())   # shared token->(fp,pp) store for stored families
    if CB_VECTOR:
        rs.append(callback_vector_infra_rust())   # shared token->(fp,pp,dim) store for vector families
    if FDF_SET:
        rs.append(callback_fdf_store_rust())       # shared token->(f,df,fdf,pp) store for fdf families
    if CB_VHANDLE:
        rs.append(callback_vhandle_store_rust())   # shared token->(f,pp,n) store + BORROWED/borrowed_contains
        _vh_shapes = {CALLBACKS[c].get("handler_shape") for c in CALLBACKS if CALLBACKS[c].get("kind") == "vhandle"}
        if _vh_shapes & {"multiroot_fdf", "multimin_fdf", "multifit_fdf"}:
            rs.append(callback_vhandle_fdf_store_rust())  # token->(f,df,fdf,pp,n) + BORROWED_MAT/borrowed_mat_cols
        if "multifit_fdf" in _vh_shapes:
            rs.append(callback_vhandle_multifit_store_rust())  # token->(f,df,fdf,pp,n,p) 6-tuple
    rs.append(callback_register_rust(carriers))
    shim = ["// @generated by emit_stub_shim.py callbacks — do not edit. #included by gsl_lind_shim.c",
            "// BEFORE the per-module *_shim.inc.c and the hand solvers — they reuse the carrier",
            "// typedef + trampoline defined here.",
            ""]
    shim += [callback_infra_c(c, CALLBACKS[c]) for c in carriers]
    rs_path = os.path.join(EX, "stub", "src", "callbacks_generated.rs")
    shim_path = os.path.join(EX, "generated", "callbacks_shim.inc.c")
    open(rs_path, "w").write("\n".join(rs))
    open(shim_path, "w").write("\n".join(shim))
    print(f"callbacks infra: {len(carriers)} carrier(s) — {', '.join(carriers)}")
    print(f"  rust : {os.path.relpath(rs_path, ROOT)}")
    print(f"  shim : {os.path.relpath(shim_path, ROOT)}")
    print("Wire-in (once): include!(\"callbacks_generated.rs\") in lib.rs (before the callback modules)")
    print("            and #include \"generated/callbacks_shim.inc.c\" in gsl_lind_shim.c (before them);")
    print("            call register_callback_upcalls() in lib() before init.")

if INFRA:
    emit_callbacks_infra()
    sys.exit(0)

if BULK:
    emit_all()
    sys.exit(0)

# --- select + emit (single module) ---------------------------------------------
prefix = mspec["include_prefix"]
exclude = set(mspec.get("exclude", []))
tp = mspec.get("type_pointer")
tp_ctor = tp["ctor"] if tp else None

# A module may pin an explicit allowlist (`only`) instead of taking the whole prefix —
# useful when a prefix spans several handle classes / shapes but this phase targets a few
# functions (e.g. the one-shot gsl_integration callback family, excluding cquad/romberg/qawo).
only = mspec.get("only")
if only:
    missing = [n for n in only if n not in records]
    if missing:
        sys.exit(f"ERROR: module '{MOD}' `only` names not in the JSON: {missing}")
    selected = sorted(only)
else:
    selected = sorted(n for n in records
                      if n.startswith(prefix) and n not in exclude and n != tp_ctor)

rs_funcs, shim_funcs, skipped = [], [], []
classes_used = {HCLASS} if HCLASS else set()
# Vector-family functions (alloc/apply/free) are emitted from config (gsl.annotations.json
# callback_vector), not from their records — the alloc is force_local (its system struct holds
# fn pointers) just like a type-pointer ctor, so exempt the whole family from the skip below.
VECTOR_FAM_NAMES = set(VECTOR_ALLOC) | set(VECTOR_APPLY) | set(VECTOR_FREE) | set(CB_VECTOR_ONESHOT)
for name in selected:
    rec = records[name]
    if rec.get("decision") == "force_local" and name not in VECTOR_FAM_NAMES:
        skipped.append((name, "force_local")); continue
    if rec.get("variadic"):
        skipped.append((name, "variadic")); continue
    try:
        rf, sf = emit_fn(name, rec, mspec.get("buf_len", {}).get(name, {}))
    except Skip as e:
        skipped.append((name, str(e))); continue
    for a in rec.get("args", []) or []:
        if a.get("kind") == "handle": classes_used.add(a["handle_class"])
    if rec.get("ret", {}).get("kind") == "handle": classes_used.add(rec["ret"]["handle_class"])
    rs_funcs.append(rf); shim_funcs.append(sf)

for hc in sorted(classes_used):
    if hc not in CLASS_IDS:
        sys.exit(f"ERROR: handle class {hc!r} has no id in emit_config.json class_ids")
# Define the const only for THIS module's own handle class; other classes used (handles
# owned by sibling modules) are referenced and resolved at lib.rs scope — defining them
# here too would duplicate the sibling's `const` and fail to compile. A module with no handle
# class of its own (e.g. deriv) defines none.
class_consts = f"const {class_const(HCLASS)}: u32 = {CLASS_IDS[HCLASS]};" if HCLASS else ""
foreign = sorted(hc for hc in classes_used if hc != HCLASS)
if foreign:
    class_consts += (("\n" if class_consts else "")
                     + "// foreign handle classes (CLASS_* defined by their owning module): "
                     + ", ".join(class_const(hc) for hc in foreign))

tp_rs_statics = tp_rs_alloc = tp_shim_externs = tp_shim_alloc = ""
if tp:
    tp_rs_statics, tp_rs_alloc, tp_shim_externs, tp_shim_alloc = emit_type_pointer(tp)

# The shared callback infra (carrier struct + stack + guard + trampoline + host upcall) is NOT
# emitted here — it lives in the once-emitted callbacks_generated.rs / callbacks_shim.inc.c
# (run `emit_stub_shim.py callbacks`). This module's wrappers only REFERENCE those symbols, so
# several callback modules can coexist without duplicate definitions.
cb_note_rs = ("// Callback wrappers below reference the shared infra in callbacks_generated.rs "
              "(carriers: " + ", ".join(sorted(CARRIERS_USED)) + ") — emit it once via "
              "`emit_stub_shim.py callbacks` and include it before this file.") if CARRIERS_USED else ""
cb_note_c  = ("// Callback forwarders below reference callbacks_shim.inc.c (carriers: "
              + ", ".join(sorted(CARRIERS_USED)) + ") — #include it before this file.") if CARRIERS_USED else ""

# --- assemble files -----------------------------------------------------------
rs = [f"// @generated by emit_stub_shim.py ({MOD}) — do not edit. include!-d by stub/src/lib.rs.",
      "// Uses call/call_f64/call_f32/call_handle/Arg/OutLen from lib.rs; c_* from core::ffi.",
      class_consts, ""]
if cb_note_rs:
    rs += [cb_note_rs, ""]
if tp:
    rs += ["// library-owned descriptors — value is the index resolved in the shim.",
           tp_rs_statics, "", tp_rs_alloc, ""]
rs += ["\n\n".join(rs_funcs), ""]

fwd = sorted({f"struct {hc};" for hc in classes_used} | ({f"struct {tp['enum_type']};"} if tp else set()))
shim = [f"// @generated by emit_stub_shim.py ({MOD}) — do not edit. #included by gsl_lind_shim.c",
        "\n".join(fwd), ""]
if cb_note_c:
    shim += [cb_note_c, ""]
if STORED_STATICS:
    # Stored-callback `set` hands GSL a carrier it keeps and re-reads across iterate(): a static,
    # not a stack local. One per carrier per module; its .function is the shared trampoline (the
    # host picks the right integrand per call via the active-integrand stack).
    def _static_init(c):
        sp = CALLBACKS[c]
        if sp.get("kind") == "fdf":
            tr = sp["trampolines"]
            return f"{{ {tr['f']}, {tr['df']}, {tr['fdf']}, 0 }}"
        return f"{{ {sp['trampoline']}, 0 }}"
    shim += ["// stored-callback carriers (kept by GSL across iterate(); trampolines in callbacks_shim.inc.c):",
             "\n".join(f"static {c} {nm} = {_static_init(c)};"
                       for c, nm in sorted(STORED_STATICS.items())),
             ""]
if tp:
    shim += [tp_shim_externs, "", tp_shim_alloc, ""]
shim += ["\n\n".join(shim_funcs), ""]

rs_path = os.path.join(EX, mspec["rs_out"]); shim_path = os.path.join(EX, mspec["shim_out"])
open(rs_path, "w").write("\n".join(rs))
open(shim_path, "w").write("\n".join(shim))

# --- report -------------------------------------------------------------------
print(f"module '{MOD}': emitted {len(rs_funcs)} fns" + (f" + {tp_ctor} (type-pointer)" if tp else ""))
print(f"  rust : {os.path.relpath(rs_path, ROOT)}")
print(f"  shim : {os.path.relpath(shim_path, ROOT)}")
print(f"  classes: " + ", ".join(f"{hc}={CLASS_IDS[hc]}" for hc in sorted(classes_used)))
if skipped:
    print(f"  SKIPPED {len(skipped)} (shape not supported):")
    for n, why in skipped:
        print(f"    {n}: {why}")
