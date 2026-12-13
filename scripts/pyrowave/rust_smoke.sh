#!/bin/bash
# Build the trusted pinned native dylib, then run the optional Rust wrapper test.
set -euo pipefail
if [[ $# -ne 1 ]]; then
  echo "usage: $0 /path/to/clean-pinned-pyrowave-checkout" >&2
  exit 2
fi
SRC="$1"
PIN=a32b05e03d70826b19d4d11ff74fe166ed74371b
[[ "$(uname)" == Darwin ]] || { echo "macOS only" >&2; exit 2; }
[[ "$(git -C "$SRC" rev-parse HEAD)" == "$PIN" ]] || { echo "PyroWave revision mismatch" >&2; exit 3; }
[[ -z "$(git -C "$SRC" status --porcelain)" ]] || { echo "PyroWave checkout must be clean" >&2; exit 3; }
command -v cmake >/dev/null && command -v clang++ >/dev/null || {
  echo "cmake and clang++ are required; no tools are installed by this script" >&2
  exit 2
}
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d -t pyrowave-rust-XXXXXX)"
trap 'rm -rf "$TMP"' EXIT
CMAKE_POLICY_VERSION_MINIMUM=3.5 cmake -S "$SRC/metal" -B "$TMP/build" -DCMAKE_BUILD_TYPE=Release
cmake --build "$TMP/build" --config Release -j "$(sysctl -n hw.ncpu 2>/dev/null || echo 4)"
[[ -f "$TMP/build/libpyrowave-metal.dylib" ]] || { echo "native dylib missing" >&2; exit 4; }
(
  cd "$ROOT/app"
  PYROWAVE_METAL_INCLUDE="$SRC/metal" \
  PYROWAVE_METAL_LIB_DIR="$TMP/build" \
  DYLD_LIBRARY_PATH="$TMP/build${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}" \
  CMAKE_POLICY_VERSION_MINIMUM=3.5 \
    cargo test --manifest-path ../platform-macos/Cargo.toml \
      --features pyrowave-experimental --lib pyrowave
)
