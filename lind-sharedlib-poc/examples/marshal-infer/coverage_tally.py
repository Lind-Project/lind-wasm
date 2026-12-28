#!/usr/bin/env python3
"""Categorized coverage tally for the GSL marshal-infer auto-generation.

Combines three data sources into one page:
  1. libgsl.marshal.json   — everything inference produced (the universe).
  2. generated/all_manifest.json — per-function emit outcome (emitted+category / skipped+reason),
     written by `emit_stub_shim.py --all`.
  3. a run_gsl_tests.sh sweep log — per-MODULE runtime outcome (RAN/CRASH/UNCOVERED, PASS/FAIL).

It answers: of the functions inference covered, how many did we AUTO-GENERATE (by shape
category), how many are not-yet-generatable (by reason), and — at module granularity, which is
all GSL's own suite gives us — how many actually RUN. It does NOT fix or re-run anything.

Usage:
  python3 coverage_tally.py [--json libgsl.marshal.json] \
      [--manifest ../../examples/08-gsl/generated/all_manifest.json] \
      [--sweep /tmp/gsl_sweep2.log]
"""
import argparse, json, os, re, sys
from collections import Counter

HERE = os.path.dirname(os.path.abspath(__file__))
EX = os.path.abspath(os.path.join(HERE, "..", "..", "examples", "08-gsl"))

ap = argparse.ArgumentParser()
ap.add_argument("--json", default=os.path.join(HERE, "libgsl.marshal.json"))
ap.add_argument("--manifest", default=os.path.join(EX, "generated", "all_manifest.json"))
ap.add_argument("--sweep", default="")
a = ap.parse_args()

def bar(): print("-" * 60)

# ---- 1. the inference universe -------------------------------------------------
n_inferred = n_handcovered = None
if os.path.exists(a.json):
    j = json.load(open(a.json))
    fns = j.get("functions", j) if isinstance(j, dict) else j
    n_inferred = len(fns)

# ---- 2. emit manifest ----------------------------------------------------------
if not os.path.exists(a.manifest):
    sys.exit(f"manifest not found: {a.manifest}\nRun `emit_stub_shim.py --all` first.")
man = json.load(open(a.manifest))
emitted, skipped = man["emitted"], man["skipped"]
already = [s for s in skipped if s["reason"] == "already-defined"]
notgen = [s for s in skipped if s["reason"] != "already-defined"]

print("=" * 60)
print("GSL marshal-infer auto-generation — coverage tally")
print("=" * 60)
if n_inferred is not None:
    print(f"inference universe : {n_inferred} functions (from {os.path.basename(a.json)})")
print(f"already hand/earlier-covered : {len(already)}")
print(f"AUTO-EMITTED (this tool)     : {len(emitted)}")
print(f"not-yet-generatable (skipped): {len(notgen)}")
print(f"  => total with generated code: {len(already) + len(emitted)}")

bar(); print("AUTO-EMITTED by shape category:")
for c, n in Counter(e["category"] for e in emitted).most_common():
    print(f"  {n:5d}  {c}")

bar(); print("NOT-YET-GENERATABLE by reason (the hand-fix backlog):")
for r, n in Counter(s["reason"] for s in notgen).most_common():
    print(f"  {n:5d}  {r}")

# ---- 3. runtime outcome (module granularity) -----------------------------------
if a.sweep and os.path.exists(a.sweep):
    ran, crash, uncov = [], [], []
    tp = tf = 0
    for ln in open(a.sweep):
        m = re.match(r'^(\S+)\s+(RAN|CRASH|UNCOVERED|HARNESS\?)\s+(\S+)\s+(\S+)', ln)
        if not m: continue
        mod, st, p, f = m.groups()
        if st == "RAN":
            ran.append(mod); tp += int(p); tf += int(f)
        elif st == "CRASH":
            crash.append(mod)
            try: tp += int(p); tf += int(f)
            except ValueError: pass
        else:
            uncov.append(mod)
    bar(); print("RUNTIME (GSL's own suite, module granularity):")
    print(f"  modules RAN      : {len(ran)}  -> {tp} assertions PASS, {tf} FAIL")
    print(f"  modules CRASHED  : {len(crash)}  ({', '.join(crash)})")
    print(f"  modules UNCOVERED: {len(uncov)}  (>=1 uncovered gsl_* symbol)")
    print(f"  green modules    : {', '.join(ran)}")
else:
    bar(); print("RUNTIME: pass --sweep <log> to fold in module run/crash/pass counts.")
print("=" * 60)
