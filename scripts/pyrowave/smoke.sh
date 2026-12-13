#!/bin/bash
# PyroWave native-Metal synthetic roundtrip smoke (macOS only, no app wiring).
#
# Builds the caller-provided upstream source (metal/CMakeLists.txt) into an
# EXTERNAL temp dir, compiles scripts/pyrowave/smoke_roundtrip.mm against
# it, and runs a bounded single-frame encode->packetize->push->decode->GPU
# readback check. Strict: any failure prints a *_FAIL line and exits nonzero.
#
# The script NEVER fetches, installs, or copies the upstream tree: pass
# --src <local checkout> explicitly. Default: pinned revision + clean tree
# are enforced (override only with the documented escape hatches).
#
# Usage:
#   scripts/pyrowave/smoke.sh --src <path-to-pyrowave-checkout> [--large] [--keep-tmp]
#
#   --src PATH     Local PyroWave checkout containing metal/pyrowave_metal.h
#                  and metal/CMakeLists.txt. Required.
#   --large        ALSO run the opt-in 1920x1080 single-frame size probe
#                  (same correctness gates, LARGE_* report lines). Single
#                  frame only: not a benchmark, not a 60 FPS claim.
#   --keep-tmp     Do not delete the temp build dir (its path is printed).
#   --allow-dirty  Run even with uncommitted changes in the source tree
#                  (loud warning; pin check still enforced).
#   --skip-pin     Run against a non-pinned revision (loud warning; for
#                  local iteration only, never for reported results).
set -euo pipefail

PIN="a32b05e03d70826b19d4d11ff74fe166ed74371b"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SRC=""
LARGE=0
KEEP_TMP=0
ALLOW_DIRTY=0
SKIP_PIN=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --src) SRC="${2:-}"; shift 2 ;;
    --large) LARGE=1; shift ;;
    --keep-tmp) KEEP_TMP=1; shift ;;
    --allow-dirty) ALLOW_DIRTY=1; shift ;;
    --skip-pin) SKIP_PIN=1; shift ;;
    -h|--help)
      sed -n '2,20p' "${BASH_SOURCE[0]}"
      exit 0 ;;
    *) echo "smoke.sh: unknown arg $1 (see --help)" >&2; exit 2 ;;
  esac
done

[[ -n "$SRC" ]] || { echo "smoke.sh: --src <path> is required" >&2; exit 2; }
[[ -d "$SRC/metal" ]] || { echo "smoke.sh: $SRC/metal not found" >&2; exit 2; }
[[ -f "$SRC/metal/pyrowave_metal.h" && -f "$SRC/metal/CMakeLists.txt" ]] \
  || { echo "smoke.sh: upstream metal/ sources missing under $SRC" >&2; exit 2; }
command -v cmake >/dev/null || { echo "smoke.sh: cmake not found" >&2; exit 2; }
command -v clang++ >/dev/null || { echo "smoke.sh: clang++ not found" >&2; exit 2; }
[[ "$(uname)" == "Darwin" ]] || { echo "smoke.sh: macOS only" >&2; exit 2; }

# Pinned-revision + clean-tree verification (no fetch, no install, read-only).
if [[ "$SKIP_PIN" -eq 0 ]]; then
  HEAD="$(git -C "$SRC" rev-parse HEAD 2>/dev/null)" \
    || { echo "smoke.sh: $SRC is not a git checkout" >&2; exit 2; }
  [[ "$HEAD" == "$PIN" ]] \
    || { echo "smoke.sh: revision mismatch: have $HEAD, pinned $PIN (use --skip-pin to override)" >&2; exit 3; }
  echo "smoke.sh: pinned revision OK $HEAD"
else
  echo "smoke.sh: WARNING --skip-pin, revision NOT verified (unreportable run)"
fi
if [[ -n "$(git -C "$SRC" status --porcelain 2>/dev/null)" ]]; then
  if [[ "$ALLOW_DIRTY" -eq 0 ]]; then
    echo "smoke.sh: source tree has uncommitted changes (use --allow-dirty to override)" >&2
    git -C "$SRC" status --porcelain | head -10 >&2
    exit 3
  fi
  echo "smoke.sh: WARNING --allow-dirty, tree is not clean (unreportable run)"
else
  echo "smoke.sh: source tree clean"
fi

TMP="$(mktemp -d -t pyrowave-smoke-XXXXXX)"
cleanup() {
  if [[ "$KEEP_TMP" -eq 1 ]]; then
    echo "smoke.sh: kept temp dir $TMP"
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT
echo "smoke.sh: build dir $TMP/build (external to repo)"

cmake -S "$SRC/metal" -B "$TMP/build" -DCMAKE_BUILD_TYPE=Release >/dev/null \
  || { echo "smoke.sh: CMAKE_FAIL" >&2; exit 4; }
cmake --build "$TMP/build" --config Release -j "$(sysctl -n hw.ncpu 2>/dev/null || echo 4)" >/dev/null \
  || { echo "smoke.sh: LIB_BUILD_FAIL" >&2; exit 4; }
DYLIB="$(ls "$TMP/build"/libpyrowave-metal.*.dylib 2>/dev/null | head -1)"
[[ -n "$DYLIB" ]] || { echo "smoke.sh: LIB_MISSING" >&2; exit 4; }
echo "smoke.sh: lib OK $DYLIB"

compile_smoke() { # $1=out $2=defines...
  local out="$1"; shift
  clang++ -std=c++14 -fobjc-arc \
    -I "$SRC/metal" \
    "$@" \
    "$REPO/scripts/pyrowave/smoke_roundtrip.mm" \
    -L "$TMP/build" -lpyrowave-metal \
    -Wl,-rpath,"$TMP/build" \
    -framework Metal -framework Foundation -framework IOSurface \
    -o "$out" \
    || { echo "smoke.sh: SMOKE_COMPILE_FAIL" >&2; exit 5; }
}

run_case() { # $1=label $2=binary
  echo "smoke.sh: --- run $1 ---"
  DYLD_LIBRARY_PATH="$TMP/build" "$2" || {
    echo "smoke.sh: ${1}_RUN_FAIL exit=$?" >&2
    return 6
  }
}

compile_smoke "$TMP/smoke" '-DSMOKE_TAG="SMOKE"'
run_case "SMOKE 128x128" "$TMP/smoke" || exit 6

if [[ "$LARGE" -eq 1 ]]; then
  # Opt-in size probe: ONE synthetic 1920x1080 frame through the same
  # gates. Correctness only; the printed ms are single-frame wall clock,
  # not a benchmark and not an FPS claim.
  compile_smoke "$TMP/smoke_large" '-DSMOKE_TAG="LARGE"' -DSMOKE_W=1920 -DSMOKE_H=1080
  run_case "LARGE 1920x1080 single-frame" "$TMP/smoke_large" || exit 6
fi

echo "smoke.sh: ALL_PASS (smoke only; no benchmark, quality, end-to-end or FPS claim)"
