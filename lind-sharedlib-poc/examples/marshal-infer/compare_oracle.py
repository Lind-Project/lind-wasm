#!/usr/bin/env python3
# Compare marshal-infer's libgsl.marshal.json against the hand-written, EXECUTED
# shims in examples/08-gsl/generated/*.inc.c -- our only real ground truth (those
# functions compiled and ran green in demo.c).
#
# For each `extern <ret> gsl_NAME(<params>);` + its `lind_gsl_NAME` shim we:
#   1. read the REAL C prototype from the `extern` line (same info DWARF carries);
#   2. derive an INDEPENDENT expected shape with simple rules (not marshal-infer's
#      dataflow): opaque-struct-ptr -> handle, const scalar*/[] -> in-buffer,
#      non-const scalar* -> out-buffer, const char* -> cstr, else scalar;
#   3. detect DIVERGENT-BY-DESIGN: the shim's own parameter list differs from the
#      extern prototype (e.g. `int idx` table replacing a `const gsl_*_type *`
#      descriptor) -- a hand-trick marshal-infer is not expected to reproduce;
#   4. bucket each function: AGREE / DIVERGENT-BY-DESIGN / MISMATCH.
#
# Usage: python3 compare_oracle.py [generated_dir] [libgsl.marshal.json] [gsl.annotations.json]
import json, os, re, sys
from collections import Counter, defaultdict

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))           # -> lind-wasm
EX   = os.path.join(ROOT, "lind-sharedlib-poc", "examples", "08-gsl")
GEN  = sys.argv[1] if len(sys.argv) > 1 else os.path.join(EX, "generated")
JSON = sys.argv[2] if len(sys.argv) > 2 else os.path.join(EX, "libgsl.marshal.json")
ANN  = sys.argv[3] if len(sys.argv) > 3 else os.path.join(HERE, "gsl.annotations.json")

handle_types = set(json.load(open(ANN)).get("handle_types", {}).keys())
records = {f["name"]: f for f in json.load(open(JSON)).get("functions", [])}

SCALARS = ("double", "float", "int", "long", "size_t", "char", "short",
           "unsigned", "complex")

def classify_c_param(ctype):
    """(category, class) from a C parameter type string. category in:
       handle / cstr / buf_in / buf_out / scalar / ptr_other."""
    t = re.sub(r"\s+", " ", ctype).strip()
    is_const = "const" in t
    is_ptr = ("*" in t) or ("[" in t)        # `double xa[]` is a pointer param
    base = t.replace("const", "").replace("*", "").replace("[", "").replace("]", "")
    base = base.replace("struct", "").strip()
    base = re.sub(r"\s+", " ", base)
    tag = base.split()[0] if base else ""
    if is_ptr:
        # A handle ONLY if it's an actual library-owned opaque type (alloc-returned,
        # in handle_types). A gsl_* pointer that is NOT in handle_types is a value
        # struct passed by reference (e.g. gsl_sf_result) -> a copy buffer, exactly
        # as the executed stub marshals it (Arg::Out + copy_nonoverlapping).
        if tag in handle_types:
            return ("handle", tag)
        if "char" in base:
            return ("cstr", "")
        # Any other pointer (scalar array or value struct) is a buffer; direction
        # from const-ness (const -> in, else out/inout).
        return ("buf_in" if is_const else "buf_out", "")
    return ("scalar", "")

def classify_c_ret(ctype):
    t = re.sub(r"\s+", " ", ctype).strip()
    if t in ("void",):
        return ("void", "")
    if "*" in t:
        base = t.replace("const", "").replace("*", "").replace("struct", "").strip()
        tag = base.split()[0] if base else ""
        if tag in handle_types:              # alloc-returned opaque handle only
            return ("handle", tag)
        return ("ptr_other", tag)
    return ("scalar", "")

def split_params(s):
    s = s.strip()
    if s in ("", "void"):
        return []
    # GSL public protos have no nested commas (no fn-ptr params in these modules)
    return [p.strip() for p in s.split(",")]

def param_base(p):
    """Type of a parameter with its trailing identifier (and []) removed:
       'const double xa[]' -> 'const double', 'struct gsl_rng * r' -> 'struct gsl_rng *'."""
    p = re.sub(r"\s+", " ", p).strip()
    p = re.sub(r"\b[A-Za-z_]\w*\s*(\[\s*\])?$", "", p).strip()
    return re.sub(r"\s+", " ", p).strip()

# ---- parse the generated shims --------------------------------------------
EXTERN = re.compile(r"\bextern\s+(.+?)\b(gsl_[A-Za-z0-9_]+)\s*\((.*?)\)\s*;", re.S)
SHIM   = re.compile(r'export_name\("lind_(gsl_[A-Za-z0-9_]+)"[^\n]*\n'
                    r'\s*(.+?)\b(lind_gsl_[A-Za-z0-9_]+)\s*\((.*?)\)\s*\{', re.S)

oracle = {}   # name -> {ret, params:[(ctype,name)], shim_params:[...]}
if not os.path.isdir(GEN):
    sys.exit(f"generated dir not found: {GEN}")
for fn in sorted(os.listdir(GEN)):
    if not fn.endswith(".inc.c"):
        continue
    text = open(os.path.join(GEN, fn)).read()
    externs = {m.group(2): (m.group(1).strip(), split_params(m.group(3)))
               for m in EXTERN.finditer(text)}
    for m in SHIM.finditer(text):
        name = m.group(1)
        shim_params = split_params(m.group(4))
        if name in externs:
            ret, params = externs[name]
            oracle[name] = {"ret": ret, "params": params, "shim_params": shim_params}

# ---- compare ---------------------------------------------------------------
def inferred_arg_cat(node):
    if not isinstance(node, dict):
        return ("?", "")
    if node.get("handle_class"):
        return ("handle", node["handle_class"])
    k = node.get("kind")
    if k == "scalar":
        return ("scalar", "")
    if k in ("ptr",):
        pointee = (node.get("pointee") or [{}])[0]
        if "char" in str(pointee.get("type", "")):
            return ("cstr", "")
        d = node.get("dir")
        if d == "in":
            return ("buf_in", "")
        if d in ("out", "inout"):
            return ("buf_out", "")
        return ("ptr_other", "")
    return (k or "?", "")

buckets = Counter()
mism = []
diverg = []
not_in_json = []

for name, o in sorted(oracle.items()):
    rec = records.get(name)
    if rec is None:
        not_in_json.append(name)
        continue

    # divergent-by-design: our shim's param types differ from the real prototype
    shim_bases = [param_base(p) for p in o["shim_params"]]
    real_bases = [param_base(p) for p in o["params"]]
    if shim_bases != real_bases:
        diverg.append((name, o["ret"], o["params"], o["shim_params"]))
        buckets["divergent-by-design"] += 1
        continue

    if rec.get("decision") == "force_local":
        # >6 raw args trip marshal-infer's LIND_RAW_ARGS_MAX=6 transport cap and
        # force-local. Our stub/shim path overrides that cap, so for a wide function
        # this is expected, not a real disagreement.
        if len(o["params"]) > 6:
            buckets["force-local-wide"] += 1
        else:
            mism.append((name, "oracle=marshal but inference=force_local", o, rec))
            buckets["mismatch"] += 1
        continue

    # compare return
    exp_ret = classify_c_ret(o["ret"])
    inf_ret = rec.get("ret", {})
    inf_ret_cat = ("handle", inf_ret.get("handle_class", "")) if inf_ret.get("kind") == "handle" \
        else ("void", "") if inf_ret.get("kind") == "void" \
        else ("scalar", "") if inf_ret.get("kind") == "scalar" \
        else (inf_ret.get("kind", "?"), "")

    # compare args (category only; handle also compares class)
    exp_args = [classify_c_param(p) for p in o["params"]]
    inf_args = [inferred_arg_cat(a) for a in (rec.get("args") or [])]

    problems = []
    if exp_ret[0] != inf_ret_cat[0] or (exp_ret[0] == "handle" and exp_ret[1] != inf_ret_cat[1]):
        problems.append(f"ret: oracle={exp_ret} infer={inf_ret_cat}")
    if len(exp_args) != len(inf_args):
        problems.append(f"argc: oracle={len(exp_args)} infer={len(inf_args)}")
    else:
        for i, (e, g) in enumerate(zip(exp_args, inf_args)):
            if e[0] != g[0] or (e[0] == "handle" and e[1] != g[1]):
                problems.append(f"arg{i}: oracle={e} infer={g}")

    if problems:
        mism.append((name, "; ".join(problems), o, rec))
        buckets["mismatch"] += 1
    else:
        buckets["agree"] += 1

# ---- report ----------------------------------------------------------------
total = len(oracle)
print(f"Oracle = {total} executed shim functions parsed from {os.path.relpath(GEN, ROOT)}")
print(f"Compared against {len(records)} marshal-infer records.\n")
print(f"  AGREE                : {buckets['agree']}")
print(f"  DIVERGENT-BY-DESIGN  : {buckets['divergent-by-design']}  (hand-tricks; expected)")
print(f"  FORCE-LOCAL-WIDE     : {buckets['force-local-wide']}  (>6 args; our path overrides the cap)")
print(f"  MISMATCH             : {buckets['mismatch']}  (investigate)")
print(f"  not in JSON          : {len(not_in_json)}")

if diverg:
    print("\n-- divergent-by-design (shim sig != real prototype; need hand-annotation) --")
    for name, ret, params, shim in diverg[:20]:
        print(f"  {name}")
        print(f"      real: ({', '.join(params)})")
        print(f"      shim: ({', '.join(shim)})")
    if len(diverg) > 20:
        print(f"  ... +{len(diverg)-20} more")

if mism:
    print("\n-- MISMATCH (same signature, different classification) --")
    for name, why, o, rec in mism[:40]:
        print(f"  {name}: {why}")
        print(f"      proto: {o['ret']} ({', '.join(o['params'])})")
    if len(mism) > 40:
        print(f"  ... +{len(mism)-40} more")

if not_in_json:
    print(f"\n-- in a shim but absent from JSON ({len(not_in_json)}) --")
    print("  " + ", ".join(not_in_json[:30]) + (" ..." if len(not_in_json) > 30 else ""))

print("\nVerdict:", "clean (only agree + by-design)" if buckets["mismatch"] == 0
      else f"{buckets['mismatch']} real mismatch(es) to review")
sys.exit(1 if buckets["mismatch"] else 0)
