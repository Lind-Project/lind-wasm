#!/usr/bin/env bash
# Configure + build marshal-infer against the lind-wasm clang+llvm-18 tree.
# Usage: lind-sharedlib-poc/tools/marshal-infer/build.sh [clean]
set -Eeuo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
BUILD_DIR="${SCRIPT_DIR}/build"

# lind-wasm repo root: marshal-infer -> tools -> lind-sharedlib-poc -> lind-wasm.
LIND_WASM_ROOT="${LIND_WASM_ROOT:-$(cd -- "${SCRIPT_DIR}/../../.." && pwd)}"

# Prefer the repo-shipped llvm-config (clang+llvm-18.* at the repo root), else PATH.
SHIPPED_LLVM="$(ls -d "${LIND_WASM_ROOT}"/clang+llvm-18*/bin/llvm-config 2>/dev/null | head -n1 || true)"
if [[ -n "${SHIPPED_LLVM}" && -x "${SHIPPED_LLVM}" ]]; then
  LLVM_CONFIG="${SHIPPED_LLVM}"
else
  LLVM_CONFIG="$(command -v llvm-config)"
fi

if [[ "${1:-}" == "clean" ]]; then
  rm -rf "${BUILD_DIR}"
fi

mkdir -p "${BUILD_DIR}"
cmake -G "Unix Makefiles" -DCMAKE_BUILD_TYPE=Release \
  -DLLVM_CONFIG="${LLVM_CONFIG}" \
  -S "${SCRIPT_DIR}" -B "${BUILD_DIR}"
make -C "${BUILD_DIR}" -j"$(nproc)"
echo "OK: ${BUILD_DIR}/marshal-infer"
