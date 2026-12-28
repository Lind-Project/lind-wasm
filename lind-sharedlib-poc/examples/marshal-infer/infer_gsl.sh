#!/usr/bin/env bash
# Generate libgsl.marshal.json for the GNU Scientific Library. Unlike zlib, GSL
# is an autotools package: its public `gsl/gsl_*.h` include dir and `config.h`
# are produced by ./configure + make, and its TUs include <config.h> and
# <gsl/gsl_xxx.h>. We don't need a full build for inference — we only need the
# headers staged into one `gsl/` dir and a config.h — so this script stages the
# headers itself and runs a host ./configure purely to emit config.h, then emits
# wasm32 bitcode (+DWARF) for every library TU and runs marshal-infer over it.
#
# Requires the ParamTree typedef-name-recovery patch: GSL exposes its opaque
# handles as fully-defined anonymous `typedef struct { ... } gsl_rng;`, whose
# only name is on the typedef. Without the patch marshal-infer sees "<anon
# struct>" for every one and the gsl.annotations.json handle_types never match.
#
# Usage: lind-sharedlib-poc/tools/marshal-infer/infer_gsl.sh [gsl-src-dir] [out.json]
#   defaults: src = <lind-wasm>/../lind-wasm-apps/gsl-2.8,
#             out = lind-sharedlib-poc/examples/08-gsl/libgsl.marshal.json
set -Eeuo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# lind-wasm repo root: marshal-infer -> tools -> lind-sharedlib-poc -> lind-wasm.
LIND_WASM_ROOT="${LIND_WASM_ROOT:-$(cd -- "${SCRIPT_DIR}/../../.." && pwd)}"
MI="${SCRIPT_DIR}/build/marshal-infer"
ANN="${SCRIPT_DIR}/gsl.annotations.json"
# GSL source (autotools tree). Same sibling the Makefile's compile_gsl.sh uses.
GSL="${1:-$(cd -- "${LIND_WASM_ROOT}/.." && pwd)/lind-wasm-apps/gsl-2.8}"
OUT="${2:-${LIND_WASM_ROOT}/lind-sharedlib-poc/examples/08-gsl/libgsl.marshal.json}"
SR="${LIND_WASM_ROOT}/src/glibc/sysroot"; [[ -d "$SR" ]] || SR="${LIND_WASM_ROOT}/build/sysroot"

# Resolve the wasm32-capable clang BINARY (same toolchain compile_gsl.sh uses),
# NOT a bare PATH `clang` — a system clang has no wasm sysroot and fails every TU.
# Accept CLANG unset, or set to the llvm root dir, its bin/ dir, or the binary itself.
resolve_clang() {
  local c="${1:-}"
  if [[ -n "$c" ]]; then
    [[ -x "$c" && ! -d "$c" ]] && { echo "$c"; return; }   # direct path to the binary
    [[ -x "$c/clang" ]]        && { echo "$c/clang"; return; }      # a bin/ dir
    [[ -x "$c/bin/clang" ]]    && { echo "$c/bin/clang"; return; }  # an llvm root dir
  fi
  local b
  b="$(ls -d "${LIND_WASM_ROOT}"/clang+llvm-*/bin/clang 2>/dev/null | head -n1 || true)"
  [[ -n "$b" ]] && { echo "$b"; return; }
  command -v clang || true
}
CLANG="$(resolve_clang "${CLANG:-}")"
[[ -x "${CLANG}" && ! -d "${CLANG}" ]] || {
  echo "no usable wasm clang binary (CLANG resolved to '${CLANG}')." >&2
  echo "  set CLANG to the clang binary, e.g. ${LIND_WASM_ROOT}/clang+llvm-18*/bin/clang" >&2
  exit 1
}
# Exactly the target + features compile_gsl.sh builds GSL with (CC_WASI + GSL_CFLAGS),
# so the TUs that compile for the real wasm library also compile here for inference.
WASM_FLAGS=(--target=wasm32-unknown-wasi --sysroot="${SR}"
            -pthread -matomics -mbulk-memory
            -fPIC -fvisibility=default -fwasm-exceptions -mllvm -wasm-enable-sjlj)

[[ -x "${MI}" ]]      || { echo "build marshal-infer first: tools/marshal-infer/build.sh" >&2; exit 1; }
[[ -f "${ANN}" ]]     || { echo "gsl.annotations.json not found next to this script" >&2; exit 1; }
[[ -d "${GSL}" ]]     || { echo "GSL source dir not found: ${GSL}" >&2; exit 1; }
[[ -f "${GSL}/configure" ]] || { echo "no ./configure in ${GSL} (not a GSL autotools tree)" >&2; exit 1; }

WORK="$(mktemp -d)"; trap 'rm -rf "${WORK}"' EXIT
INC="${WORK}/include"; BC="${WORK}/bc"; CFG="${WORK}/cfg"
mkdir -p "${INC}/gsl" "${BC}" "${CFG}"

# [1/4] Stage every public header into one gsl/ dir, so <gsl/gsl_xxx.h> resolves
# without a full `make`. (GSL's build does this by symlinking into ./gsl.)
find "${GSL}" -maxdepth 2 -name 'gsl_*.h' -not -path '*/test/*' -exec cp -f {} "${INC}/gsl/" \;
# gsl_version.h / gsl_types.h etc. are generated at configure time; configure below
# writes them into the build tree, copied in step 2.
echo "[1/4] staged $(ls "${INC}/gsl" | wc -l | tr -d ' ') public headers"

# [2/4] Get config.h + generated headers. Prefer the ones compile_gsl.sh already
# produced in build-wasm/ (the exact wasm macro set the real library was built with);
# otherwise fall back to a native host ./configure (we never run its make — we only
# want the macro soup the .c files #include).
BUILD_WASM="${GSL}/build-wasm"
if [[ -f "${BUILD_WASM}/config.h" ]]; then
  cp -f "${BUILD_WASM}/config.h" "${INC}/"
  find "${BUILD_WASM}" -name 'gsl_*.h' -exec cp -f {} "${INC}/gsl/" \; 2>/dev/null || true
  echo "[2/4] reused config.h + generated headers from build-wasm/"
else
  ( cd "${CFG}" && "${GSL}/configure" --quiet >/dev/null 2>&1 ) \
    || { echo "configure failed (need autotools on host, or run compile_gsl.sh first)" >&2; exit 1; }
  cp -f "${CFG}/config.h" "${INC}/" 2>/dev/null || true
  find "${CFG}" -name 'gsl_*.h' -exec cp -f {} "${INC}/gsl/" \; 2>/dev/null || true
  echo "[2/4] config.h + generated headers staged (host configure)"
fi

# [3/4] Emit wasm32 bitcode (+DWARF) for every library TU. Skip the test/ dir and
# per-module *_test*.c / test.c (not part of the shipped library). TUs that fail
# to compile standalone are skipped (same tolerance as infer_zlib.sh) — inference
# runs over whatever bitcode we get, intersected with the exports list.
n_ok=0; n_skip=0; ERR1="${WORK}/last.err"; FIRSTERR="${WORK}/first-fail.err"; FIRSTF=""
while IFS= read -r f; do
  base="$(basename "${f%.c}")"; mod="$(basename "$(dirname "$f")")"
  if "${CLANG}" "${WASM_FLAGS[@]}" -g -O1 -emit-llvm -c \
        "$f" -o "${BC}/${mod}__${base}.bc" \
        -I"${INC}" -I"${INC}/gsl" -I"${GSL}" -I"$(dirname "$f")" 2>"${ERR1}"; then
    n_ok=$((n_ok+1))
  else
    n_skip=$((n_skip+1))
    [[ -n "${FIRSTF}" ]] || { FIRSTF="$f"; cp -f "${ERR1}" "${FIRSTERR}"; }  # keep first failure
  fi
done < <(find "${GSL}" -name '*.c' \
           -not -path '*/test/*' -not -path '*/doc/*' \
           -not -name '*test*.c' -not -name 'test.c' -not -name 'demo*.c')
echo "[3/4] bitcode: ${n_ok} TUs compiled, ${n_skip} skipped"

# Never hand marshal-infer an empty file set (its "not enough positional arguments").
# If nothing compiled, show the first real error so this isn't a silent dead end.
if [[ "${n_ok}" -eq 0 ]]; then
  echo "ERROR: 0 TUs compiled — the wasm clang invocation is failing. Clang: ${CLANG}" >&2
  echo "       sysroot: ${SR}" >&2
  echo "       first failure (${FIRSTF}):" >&2
  sed -n '1,40p' "${FIRSTERR}" >&2 2>/dev/null || true
  echo "" >&2
  echo "Reproduce the single failing command:" >&2
  echo "  ${CLANG} ${WASM_FLAGS[*]} -g -O1 -emit-llvm -c '${FIRSTF}' -o /tmp/x.bc -I'${INC}' -I'${INC}/gsl' -I'${GSL}' -I'$(dirname "${FIRSTF}")'" >&2
  exit 1
fi

# Exports = every gsl_*/cblas_* function prototype declared in the staged public
# headers. marshal-infer intersects this with functions actually defined in the
# bitcode, so a loose over-list is fine.
grep -ohE '(gsl|cblas)_[A-Za-z0-9_]+ *\(' "${INC}/gsl/"*.h \
  | sed -E 's/ *\(.*//' | sort -u > "${WORK}/exports.txt"
echo "      $(wc -l < "${WORK}/exports.txt" | tr -d ' ') exported names"

# [4/4] infer + filter to exports -> OUT
echo "[4/4] infer -> ${OUT}"
# shellcheck disable=SC2046
"${MI}" --json --module libgsl \
        --exports "${WORK}/exports.txt" \
        --annotations "${ANN}" \
        -o "${OUT}" $(find "${BC}" -name '*.bc')
echo "OK: ${OUT}"
