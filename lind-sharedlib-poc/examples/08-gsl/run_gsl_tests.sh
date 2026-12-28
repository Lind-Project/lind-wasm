#!/usr/bin/env bash
# Run GSL's OWN per-module test suite against the sandboxed stub, and aggregate.
#
# Each GSL module ships <mod>/test.c using the gsl_test framework (test/results.c).
# We compile each test host-native and link it against our stub libgsl.so (which
# forwards every gsl_* into the sandbox) — exactly like demo.c, just bigger. A module
# links only if the stub exports every gsl_* its test calls; modules we haven't covered
# yet fail to link and are reported as UNCOVERED (not counted as failures).
#
# Output: per-module PASS/FAIL counts + grand totals + the coverage frontier.
#
# Usage: ./run_gsl_tests.sh [module ...]   (default: all modules with a test.c)
set -uo pipefail

EX="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${EX}/../../.." && pwd)"
GSL="${GSL_SRC:-$(cd -- "${REPO_ROOT}/.." && pwd)/lind-wasm-apps/gsl-2.8}"
LINDFS="${REPO_ROOT}/lindfs"
STUB="${EX}/stub/target/release"
SHIM="${LINDFS}/sharedlib-poc/gsl/gsl_lind_shim.cwasm"
GSL_CWASM="${LINDFS}/lib/libgsl.so"
PRELOAD="env=${LINDFS}/lib/libc.cwasm,env=${LINDFS}/lib/libm.cwasm,env=${GSL_CWASM}"
CC="${CC:-cc}"
TIMEOUT="${TIMEOUT:-120}"
# Engine fpcast flag passed to the sandbox (lind-boot's CliOptions::for_sandboxed_lib reads
# LIND_ENABLE_FPCAST). Default 0 to MATCH examples/08-gsl/Makefile (FPCAST ?= 0): the shim is
# built --fpcast-emu and GSL's fpcast is baked in at compile time, so the engine normally must
# not double-apply it. Callback modules (integration/roots/min/ode) are the open question —
# run them at 0 AND 1 (FPCAST=1 ./run_gsl_tests.sh integration …) and keep whichever is green.
FPCAST="${LIND_ENABLE_FPCAST:-0}"
OUT="${EX}/build/gsltests"; mkdir -p "${OUT}"

[[ -f "${GSL}/test/results.c" ]] || { echo "GSL source not found at ${GSL} (set GSL_SRC)"; exit 1; }
[[ -f "${STUB}/libgsl.so" ]]     || { echo "stub not built — run 'make host shim' first"; exit 1; }
[[ -f "${SHIM}" ]]               || { echo "shim not built — run 'make shim' first"; exit 1; }

# Stage every public header (incl. gsl_test.h from test/) + config.h into one gsl/ dir,
# so host compilation of <mod>/test.c resolves <gsl/...>.
INC="${OUT}/include"; mkdir -p "${INC}/gsl"
find "${GSL}" -maxdepth 2 -name 'gsl_*.h' -exec cp -f {} "${INC}/gsl/" \; 2>/dev/null
[[ -f "${GSL}/build-wasm/config.h" ]] && cp -f "${GSL}/build-wasm/config.h" "${INC}/"
find "${GSL}/build-wasm" -name 'gsl_*.h' -exec cp -f {} "${INC}/gsl/" \; 2>/dev/null || true

mods=("$@"); [[ ${#mods[@]} -eq 0 ]] && mapfile -t mods < <(
  for d in "${GSL}"/*/test.c; do basename "$(dirname "$d")"; done | sort)

run_env=(env "LIND_MODULE=${SHIM}" "LIND_PRELOAD=${PRELOAD}" "LIND_ENABLE_FPCAST=${FPCAST}"
         "LD_LIBRARY_PATH=${STUB}" "GSL_TEST_VERBOSE=1")
echo "(engine fpcast = ${FPCAST})"

printf "%-16s %-12s %8s %8s\n" MODULE STATUS PASS FAIL
printf '%.0s-' {1..48}; echo
TP=0; TF=0; NRUN=0; NUNCOV=0; NCRASH=0; TMISS=0; UNCOV=(); NEAR=(); HARN=()
for m in "${mods[@]}"; do
  t="${GSL}/${m}/test.c"; [[ -f "$t" ]] || continue
  bin="${OUT}/test_${m}"; lerr="${OUT}/${m}.link.err"; rout="${OUT}/${m}.out"
  # Companion test sources: GSL splits each module's test across helper .c files
  # (test_funcs.c, signals.c, tests.c, ...) listed in its Makefile.am *_SOURCES.
  # Our driver must compile those too, else their helpers (cqf1, Nrosenbrock,
  # test_amax, ...) link-fail — a HARNESS gap, not a missing gsl_* stub.
  srcs=("$t")
  mk="${GSL}/${m}/Makefile.am"
  if [[ -f "$mk" ]]; then
    while IFS= read -r f; do
      [[ -z "$f" || "$f" == "test.c" ]] && continue
      [[ -f "${GSL}/${m}/$f" ]] && srcs+=("${GSL}/${m}/$f")
    done < <(awk '
      BEGIN{c=0}
      {
        if (c) { line=$0 }
        else if ($0 ~ /_SOURCES[ \t]*=/ && $0 ~ /test/) { line=$0; sub(/^[^=]*=/,"",line); c=1 }
        else next
        cont = (line ~ /\\[ \t]*$/); gsub(/\\[ \t]*$/,"",line)
        n=split(line,a,/[ \t]+/); for(i=1;i<=n;i++) if(a[i] ~ /\.c$/) print a[i]
        if(!cont) c=0
      }' "$mk")
  fi
  # compile + link against the stub
  if ! "${CC}" "${srcs[@]}" "${GSL}/test/results.c" \
        -I"${INC}" -I"${INC}/gsl" -I"${GSL}/test" -I"${GSL}" -I"${GSL}/${m}" \
        -L"${STUB}" -lgsl -lm -o "${bin}" 2>"${lerr}"; then
    mapfile -t missarr < <(grep -oE "undefined reference to \`[A-Za-z_][A-Za-z0-9_]*'" "${lerr}" \
                           | sed -E "s/.*\`([A-Za-z0-9_]+)'/\1/" | sort -u)
    nmiss=${#missarr[@]}
    # Split the gap: library symbols (gsl_*, cblas_* from libgslcblas) = inference/scope
    # gap (counted, not fixed here); anything else = residual harness gap (a companion
    # test source we still didn't compile — a real driver bug to chase).
    mapfile -t gslmiss  < <(printf '%s\n' "${missarr[@]}" | grep -E '^(gsl_|cblas_)' || true)
    mapfile -t harnmiss < <(printf '%s\n' "${missarr[@]}" | grep -vE '^(gsl_|cblas_)' || true)
    ngsl=${#gslmiss[@]}; nharn=${#harnmiss[@]}
    fileio=""; printf '%s\n' "${gslmiss[@]}" | grep -qE 'f(read|write|printf|scanf|open)' && fileio=" [FILE*]"
    tag="UNCOVERED"; [[ $nharn -gt 0 ]] && tag="HARNESS?"
    printf "%-16s %-12s %8s %8s  gsl:%d harness:%d : %s%s\n" "$m" "$tag" "-" "-" \
           "$ngsl" "$nharn" "$(printf '%s ' "${gslmiss[@]:0:3}" "${harnmiss[@]:0:3}")" "$fileio"
    NUNCOV=$((NUNCOV+1)); TMISS=$((TMISS+ngsl)); UNCOV+=("$m")
    [[ $ngsl -le 5 && $nharn -eq 0 ]] && NEAR+=("$m($ngsl)")
    [[ $nharn -gt 0 ]] && HARN+=("$m(${harnmiss[0]:-?})")
    continue
  fi
  # run under the sandbox env with a timeout
  if timeout "${TIMEOUT}" "${run_env[@]}" "${bin}" >"${rout}" 2>&1; then rc=0; else rc=$?; fi
  p=$(grep -c '^PASS:' "${rout}"); f=$(grep -c '^FAIL:' "${rout}")
  TP=$((TP+p)); TF=$((TF+f))
  if [[ $rc -ge 124 ]]; then
    printf "%-16s %-12s %8s %8s  (timeout/abort rc=%s)\n" "$m" "CRASH" "$p" "$f" "$rc"; NCRASH=$((NCRASH+1))
  else
    printf "%-16s %-12s %8s %8s\n" "$m" "RAN" "$p" "$f"; NRUN=$((NRUN+1))
  fi
done

echo; printf '%.0s=' {1..48}; echo
echo "modules: ${NRUN} ran, ${NCRASH} crashed, ${NUNCOV} uncovered (of $((NRUN+NCRASH+NUNCOV)))"
echo "assertions: ${TP} PASS, ${TF} FAIL"
echo "uncovered modules need ${TMISS} distinct gsl_* symbols (inference/feature gaps) in total"
[[ ${#HARN[@]} -gt 0 ]] && echo "STILL HARNESS-BLOCKED (non-gsl_ symbol — fix the driver, not inference): ${HARN[*]}"
[[ ${#NEAR[@]} -gt 0 ]] && echo "nearly covered (<=5 gsl_* missing): ${NEAR[*]}"
[[ ${#UNCOV[@]} -gt 0 ]] && echo "uncovered modules: ${UNCOV[*]}"
echo "(per-module output in ${OUT}/<mod>.out, link errors in <mod>.link.err)"
