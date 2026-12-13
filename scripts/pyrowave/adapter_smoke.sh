#!/bin/bash
# Standalone adapter test. No fetch/install and no app linkage.
set -euo pipefail
usage() { echo "usage: $0 --src PINNED_CLEAN_CHECKOUT"; }
SRC=""
while (($#)); do
  case "$1" in
    --src) SRC="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done
[[ -n "$SRC" && -d "$SRC/metal" ]] || { usage >&2; exit 2; }
[[ "$(uname)" == Darwin ]] || { echo "macOS only" >&2; exit 2; }
command -v cmake >/dev/null && command -v clang++ >/dev/null || { echo "cmake and clang++ required" >&2; exit 2; }
PIN=a32b05e03d70826b19d4d11ff74fe166ed74371b
[[ "$(git -C "$SRC" rev-parse HEAD)" == "$PIN" ]] || { echo "revision mismatch" >&2; exit 3; }
[[ -z "$(git -C "$SRC" status --porcelain)" ]] || { echo "source checkout is dirty" >&2; exit 3; }
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d -t pyrowave-adapter-XXXXXX)"
trap 'rm -rf "$TMP"' EXIT
cmake -S "$SRC/metal" -B "$TMP/build" -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build "$TMP/build" --config Release -j "$(sysctl -n hw.ncpu 2>/dev/null || echo 4)" >/dev/null
LIB="$TMP/build/libpyrowave-metal.dylib"
[[ -f "$LIB" ]] || { echo "pinned-source dylib build missing: $LIB" >&2; exit 4; }
clang++ -std=c++14 -fobjc-arc \
  -I "$ROOT/platform-macos/src/pyrowave" -I "$SRC/metal" \
  "$ROOT/platform-macos/src/pyrowave/adapter.mm" \
  "$ROOT/platform-macos/src/pyrowave/adapter_test.mm" \
  "$LIB" -Wl,-rpath,"$(dirname "$LIB")" \
  -framework Metal -framework Foundation -framework IOSurface \
  -o "$TMP/adapter_test"
DYLD_LIBRARY_PATH="$(dirname "$LIB")" "$TMP/adapter_test"
