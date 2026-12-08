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
STORED_SET  = {}   # set func    -> (family spec, key_arg)
STORED_ITER = {}   # iterate func-> (family spec, key_arg)
STORED_FREE = {}   # free func   -> (family spec, key_arg)
for _fam, _spec in CB_STORED.items():
    _ka = _spec.get("key_arg", 0)
    STORED_SET[_spec["set"]] = (_spec, _ka)
    for _it in _spec.get("iterate", []):
        STORED_ITER[_it] = (_spec, _ka)
    if _spec.get("free"):
        STORED_FREE[_spec["free"]] = (_spec, _ka)
STORED_STATICS = {}   # carrier -> C static carrier var name (one per module, for stored `set`)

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
    lines = "\n".join(
        f"    register_upcall({CALLBACKS[c]['slot']}, Box::new({CALLBACKS[c]['handler']}));"
        for c in carriers)
    return ("// Called from lib()'s init, BEFORE the sandbox is created.\n"
            "pub fn register_callback_upcalls() {\n" + lines + "\n}\n")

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

def callback_infra_c(carrier, spec):
    """Shared C infra for one carrier, emitted ONCE: the carrier typedef and the exported
    trampoline. Exported (not static) so fpcast/apply_GOT_relocs gives it a $fpcast_emu$
    thunk — the raw funcref's type would otherwise be rejected by the guest's call_indirect."""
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

def emit_fn(name, rec, blen=None):
    blen = blen if blen is not None else {}   # {arg_index(str): count_arg_index(int)}
    cb = [(i, a) for i, a in enumerate(rec.get("args", []) or []) if a.get("kind") == "callback"]
    if cb:
        return emit_callback_fn(name, rec, cb, blen)
    if name in STORED_ITER:
        return emit_stored_iterate(name, rec)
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
        if rec["ret"].get("kind") == "handle" or any(a.get("kind") == "handle" for a in args):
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
        if rec["ret"].get("kind") == "handle": classes_used.add(rec["ret"]["handle_class"])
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
for name in selected:
    rec = records[name]
    if rec.get("decision") == "force_local":
        skipped.append((name, "force_local")); continue
    if rec.get("variadic"):
        skipped.append((name, "variadic")); continue
    try:
        rf, sf = emit_fn(name, rec, mspec.get("buf_len", {}).get(name, {}))
    except Skip as e:
        skipped.append((name, str(e))); continue
    for a in rec.get("args", []) or []:
        if a.get("kind") == "handle": classes_used.add(a["handle_class"])
    if rec["ret"].get("kind") == "handle": classes_used.add(rec["ret"]["handle_class"])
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
    shim += ["// stored-callback carriers (kept by GSL across iterate(); trampoline in callbacks_shim.inc.c):",
             "\n".join(f"static {c} {nm} = {{ {CALLBACKS[c]['trampoline']}, 0 }};"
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
