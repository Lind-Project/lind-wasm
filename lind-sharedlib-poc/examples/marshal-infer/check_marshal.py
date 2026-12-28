#!/usr/bin/env python3
# Sanity-check a libgsl.marshal.json produced by infer_gsl.sh. Three things matter:
#   [A] the anon-typedef patch worked  -> no "<anon ...>" type names leak through;
#   [B] handles carry real GSL typedef names that exist in gsl.annotations.json;
#   [C] the inference AGREES with the modules we already hand-wrote (rng/interp/
#       blas/vector/matrix ...), which are the oracle for the mechanical surface.
# Plus a coverage summary. Exit code 0 = all asserts passed, 1 = something failed.
#
# Usage: python3 check_marshal.py [libgsl.marshal.json] [gsl.annotations.json]
#   defaults: ../../examples/08-gsl/libgsl.marshal.json  and  ./gsl.annotations.json
import json, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
# marshal-infer -> tools -> lind-sharedlib-poc -> lind-wasm
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
JSON = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    ROOT, "lind-sharedlib-poc", "examples", "08-gsl", "libgsl.marshal.json")
ANN = sys.argv[2] if len(sys.argv) > 2 else os.path.join(HERE, "gsl.annotations.json")

doc = json.load(open(JSON))
handle_types = set(json.load(open(ANN)).get("handle_types", {}).keys())
funcs = doc.get("functions", [])
by_name = {f["name"]: f for f in funcs}

fails = []
def check(cond, msg):
    if not cond:
        fails.append(msg)

def walk(node):
    """Yield every node in a param/ret tree (self + pointee/fields children)."""
    if not isinstance(node, dict):
        return
    yield node
    for k in ("pointee", "fields"):
        for c in node.get(k, []) or []:
            yield from walk(c)

def all_nodes(f):
    for a in f.get("args", []) or []:
        yield from walk(a)

print(f"== {os.path.relpath(JSON, ROOT)} ==")
print(f"module={doc.get('module')}  function_count={doc.get('function_count')}  "
      f"({len(funcs)} records)\n")

# ---------------------------------------------------------------- [A] no <anon>
anon = []
for f in funcs:
    for n in all_nodes(f):
        if str(n.get("type", "")).startswith("<anon"):
            anon.append((f["name"], n.get("type")))
    r = f.get("ret", {})
    if str(r.get("handle_class", "")).startswith("<anon"):
        anon.append((f["name"], "ret:" + r.get("handle_class")))
check(not anon, f"[A] {len(anon)} node(s) still named '<anon...>' (patch not applied?)")
print(f"[A] anon-typedef leak:   {'FAIL' if anon else 'PASS'}  "
      f"({len(anon)} offenders)" + (f"  e.g. {anon[:3]}" if anon else ""))

# ----------------------------------------------- [B] handle classes are real
hc_seen = set()
bad_hc = []
for f in funcs:
    hcs = [n.get("handle_class") for n in all_nodes(f) if n.get("handle_class")]
    rhc = f.get("ret", {}).get("handle_class")
    if rhc:
        hcs.append(rhc)
    for hc in hcs:
        hc_seen.add(hc)
        if hc not in handle_types:
            bad_hc.append((f["name"], hc))
check(not bad_hc, f"[B] {len(bad_hc)} handle_class value(s) not in gsl.annotations.json")
print(f"[B] handle classes:      {'FAIL' if bad_hc else 'PASS'}  "
      f"({len(hc_seen)}/{len(handle_types)} annotated handle types exercised)"
      + (f"  bad: {bad_hc[:3]}" if bad_hc else ""))

# -------------------------------- [C] agreement with the hand-written modules
# alloc/new constructors must infer a handle return of the matching class.
ctors = [f for f in funcs if f["name"].endswith(("_alloc", "_calloc", "_new"))
         and f.get("decision") == "marshal"]
ctor_bad = [f["name"] for f in ctors
            if f.get("ret", {}).get("kind") != "handle"
            or not f.get("ret", {}).get("handle_class")]
check(len(ctor_bad) <= len(ctors) * 0.1,
      f"[C] {len(ctor_bad)}/{len(ctors)} *_alloc/_new ctors did not infer a handle return")
print(f"[C] ctor->handle return: {'FAIL' if len(ctor_bad) > len(ctors)*0.1 else 'PASS'}  "
      f"({len(ctors)-len(ctor_bad)}/{len(ctors)} ok)"
      + (f"  miss: {ctor_bad[:5]}" if ctor_bad else ""))

def shape(f):
    if f is None:
        return "   (absent from JSON)"
    if f.get("decision") == "force_local":
        return "   decision=force_local"
    r = f["ret"]
    rs = r["kind"] + (f":{r['handle_class']}" if r.get("handle_class") else "")
    args = []
    for a in f.get("args", []) or []:
        t = a.get("type")
        hc = a.get("handle_class")
        d = a.get("dir")
        args.append((hc or t) + (f"[{d}]" if d and d not in ("na", "unknown") else ""))
    return f"   ret={rs}  args=({', '.join(args)})"

print("\n[C] spot-check against known-correct hand-written functions:")
for name in ["gsl_rng_alloc", "gsl_rng_uniform", "gsl_rng_free",
             "gsl_vector_alloc", "gsl_vector_set", "gsl_vector_get",
             "gsl_matrix_alloc", "gsl_spline_alloc", "gsl_spline_eval",
             "gsl_interp_accel_alloc", "gsl_blas_ddot", "gsl_blas_dgemm",
             "gsl_sf_bessel_J0"]:
    print(f"  {name:<24}{shape(by_name.get(name))}")

# ------------------------------------------------------------- coverage summary
from collections import Counter
dec = Counter(f.get("decision") for f in funcs)
ret = Counter(f.get("ret", {}).get("kind", "-") for f in funcs
              if f.get("decision") == "marshal")
nwarn = sum(1 for f in funcs if f.get("warnings"))
print("\n[coverage]")
print(f"  decision: " + ", ".join(f"{k}={v}" for k, v in dec.most_common()))
print(f"  ret.kind: " + ", ".join(f"{k}={v}" for k, v in ret.most_common()))
print(f"  functions with warnings: {nwarn}")

print("\n" + ("FAILED:\n  - " + "\n  - ".join(fails) if fails else "ALL CHECKS PASSED"))
sys.exit(1 if fails else 0)
