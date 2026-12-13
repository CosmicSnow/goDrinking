#!/bin/bash
# Build a self-contained EXPERIMENTAL arm64 macOS .app with the native
# PyroWave Metal codec bundled in Contents/Frameworks, for later two-Mac
# loopback trials. Separate output from the approved H264/VPN packages.
#
# Preconditions (enforced, fail closed): macOS arm64 host, fresh web build
# first, explicit pinned CLEAN official upstream PyroWave checkout
# (a32b05e03d70826b19d4d11ff74fe166ed74371b), native dylib compiled in a
# temporary build dir (MIT LICENSE copied into the bundle), offline+locked
# Cargo, bundled helper identical to the VPN script, unsigned Tauri bundle
# (--no-sign, no developer identity, no notarize). Relocation is the audited
# SMALLEST form: ONE install_name_tool -change of the dylib ID recorded at
# link time (@rpath/libpyrowave-metal.1.dylib) to the absolute-free
# @loader_path/../Frameworks/<name>; rpaths are only ever deleted when they
# name the temporary build dir, never added. Ad-hoc codesign (-s -) is for
# local integrity only and preserves existing entitlements when present
# (verified absent on --no-sign output). No hidden env is needed by the END
# USER at runtime: PYROWAVE_METAL_* are build-time only and no absolute
# build paths may remain in the staged binary (verified).
#
# This script does NOT run until the native/UI writers' tests gate the
# actual bundle build. Do not publish, upload, or install its output.
set -euo pipefail

PIN=a32b05e03d70826b19d4d11ff74fe166ed74371b
DYLIB_ID="@rpath/libpyrowave-metal.1.dylib"
DYLIB_BASENAME="libpyrowave-metal.1.dylib"
RELOCATED="@loader_path/../Frameworks/libpyrowave-metal.1.dylib"

usage() {
  echo "usage: $0 /path/to/clean-pinned-pyrowave-checkout [--output /fresh/path/goDrinking-local-pyrowave-exp-VERSION-arm64.app]"
}

SRC=""
OUTPUT=""
while (($#)); do
  case "$1" in
    --output)
      [[ $# -ge 2 ]] || { usage >&2; exit 2; }
      OUTPUT="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --*)
      usage >&2
      exit 2
      ;;
    *)
      [[ -z "$SRC" ]] || { usage >&2; exit 2; }
      SRC="$1"
      shift
      ;;
  esac
done
[[ -n "$SRC" ]] || { usage >&2; exit 2; }
[[ -d "$SRC/.git" ]] || { echo "pinned local checkout not found: $SRC" >&2; exit 2; }
[[ "$(git -C "$SRC" rev-parse HEAD)" == "$PIN" ]] || {
  echo "PyroWave revision mismatch (expected $PIN)" >&2
  exit 3
}
[[ -z "$(git -C "$SRC" status --porcelain)" ]] || {
  echo "PyroWave checkout must be clean" >&2
  exit 3
}
[[ -f "$SRC/LICENSE" ]] || { echo "upstream LICENSE missing: $SRC/LICENSE" >&2; exit 3; }

[[ "$(uname -s)" == "Darwin" ]] || {
  echo "local PyroWave app build requires macOS" >&2
  exit 2
}
for cmd in node npm python3 ditto cargo rustc cmake clang++ otool install_name_tool codesign lipo; do
  command -v "$cmd" >/dev/null 2>&1 || {
    echo "missing required tool: $cmd" >&2
    exit 2
  }
done
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="$ROOT/app"
HOST_TRIPLE="$(cd "$APP" && rustc -vV | awk '/^host:/ { print $2 }')"
[[ "$HOST_TRIPLE" == "aarch64-apple-darwin" ]] || {
  echo "experimental PyroWave bundle is arm64 local only; refusing host triple: ${HOST_TRIPLE:-unknown}" >&2
  exit 2
}
VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$ROOT/package.json")"
if [[ -z "$OUTPUT" ]]; then
  OUTPUT="$ROOT/e2e-artifacts/goDrinking-local-pyrowave-exp-$VERSION-$HOST_TRIPLE.app"
elif [[ "$OUTPUT" != /* ]]; then
  OUTPUT="$ROOT/$OUTPUT"
fi
[[ "$OUTPUT" == *.app ]] || { echo "output path must end in .app" >&2; exit 2; }
[[ ! -e "$OUTPUT" && ! -L "$OUTPUT" ]] || {
  echo "refusing to overwrite existing output: $OUTPUT" >&2
  exit 2
}
OUTPUT_PARENT="$(dirname "$OUTPUT")"
[[ -d "$OUTPUT_PARENT" ]] || {
  echo "output parent must already exist: $OUTPUT_PARENT" >&2
  exit 2
}
CARGO_TARGET_DIR="${LOCAL_PYROWAVE_CARGO_TARGET_DIR:-$APP/target}"
if [[ "$CARGO_TARGET_DIR" != /* ]]; then
  CARGO_TARGET_DIR="$ROOT/$CARGO_TARGET_DIR"
fi
[[ -d "$(dirname "$CARGO_TARGET_DIR")" ]] || {
  echo "Cargo target cache parent must exist: $(dirname "$CARGO_TARGET_DIR")" >&2
  exit 2
}
CARGO_TARGET_DIR="$(cd "$(dirname "$CARGO_TARGET_DIR")" && pwd)/$(basename "$CARGO_TARGET_DIR")"
TAURI_BUNDLE="$CARGO_TARGET_DIR/release/bundle/macos/goDrinking.app"
[[ ! -e "$TAURI_BUNDLE" && ! -L "$TAURI_BUNDLE" ]] || {
  echo "refusing to overwrite existing Tauri build output: $TAURI_BUNDLE" >&2
  echo "set LOCAL_PYROWAVE_CARGO_TARGET_DIR to a separate prewarmed Cargo target cache" >&2
  exit 2
}

TMP="$(mktemp -d "${TMPDIR:-/tmp}/golive-local-pyrowave.XXXXXX")"
METAL_BUILD="$TMP/metal-build"
SIDECAR_DIR=""
OUTPUT_STAGE=""
OUTPUT_OWNED=0
cleanup() {
  [[ -z "$SIDECAR_DIR" ]] || rm -rf "$SIDECAR_DIR"
  [[ -z "$OUTPUT_STAGE" ]] || rm -rf "$OUTPUT_STAGE"
  if [[ "$OUTPUT_OWNED" -eq 1 ]]; then
    rm -rf "$OUTPUT"
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT
mkdir -p "$APP/target/release/sidecars"
SIDECAR_DIR="$(mktemp -d "$APP/target/release/sidecars/local-pyrowave.XXXXXX")"
SIDECAR_BASE="$SIDECAR_DIR/goDrinking-video"
SIDECAR_REL="${SIDECAR_BASE#"$APP/"}"
OUTPUT_STAGE="$(mktemp -d "$OUTPUT_PARENT/.local-pyrowave-stage.XXXXXX")"

echo "local-pyrowave: building fresh web frontend"
npm --prefix "$APP/web" run build

echo "local-pyrowave: building golive-video helper for $HOST_TRIPLE"
(cd "$APP" && CARGO_TARGET_DIR="$CARGO_TARGET_DIR" CARGO_NET_OFFLINE=true \
  CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo build --release --locked \
  --bin golive-video --features video-helper-bin)
install -m 755 "$CARGO_TARGET_DIR/release/golive-video" "$SIDECAR_BASE-$HOST_TRIPLE"

python3 - "$TMP/tauri-config.json" "$SIDECAR_REL" <<'PY'
import json, sys
with open(sys.argv[1], "w", encoding="utf-8") as config:
    json.dump({"bundle": {"externalBin": [sys.argv[2]]}}, config)
PY

echo "local-pyrowave: compiling pinned native Metal dylib in temporary build dir"
CMAKE_POLICY_VERSION_MINIMUM=3.5 cmake \
  -S "$SRC/metal" -B "$METAL_BUILD" -DCMAKE_BUILD_TYPE=Release
cmake --build "$METAL_BUILD" --config Release \
  -j "$(sysctl -n hw.ncpu 2>/dev/null || echo 4)"
[[ -f "$METAL_BUILD/$DYLIB_BASENAME" ]] || {
  echo "native dylib missing: $METAL_BUILD/$DYLIB_BASENAME" >&2
  exit 4
}

# Keep feature selection explicit: experimental codec only via this script.
# --no-sign disables identity-based signing. PYROWAVE_METAL_* are
# build-time only; the staged bundle below must resolve the dylib with no
# hidden env (verified absolute-free).
echo "local-pyrowave: bundling experimental unsigned .app (no publish/notarize)"
(cd "$APP" && CARGO_TARGET_DIR="$CARGO_TARGET_DIR" CARGO_NET_OFFLINE=true \
  PYROWAVE_METAL_INCLUDE="$SRC/metal" \
  PYROWAVE_METAL_LIB_DIR="$METAL_BUILD" \
  CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo tauri build \
  --features pyrowave-experimental,gamepad-ojd --bundles app --no-sign --ci \
  --config "$TMP/tauri-config.json" -- --locked)

BUNDLE="$TAURI_BUNDLE"
MAIN="$BUNDLE/Contents/MacOS/goDrinking"
HELPER="$BUNDLE/Contents/MacOS/goDrinking-video"
[[ -d "$BUNDLE" ]] || { echo "expected app bundle missing: $BUNDLE" >&2; exit 4; }
[[ -x "$MAIN" ]] || { echo "bundle main executable missing or not executable" >&2; exit 4; }
[[ -x "$HELPER" ]] || { echo "bundle helper missing or not executable" >&2; exit 4; }

# All surgery happens on the staged copy, never on the Tauri build output.
STAGED_APP="$OUTPUT_STAGE/goDrinking.app"
ditto "$BUNDLE" "$STAGED_APP"
MAIN_EXE="$STAGED_APP/Contents/MacOS/goDrinking"
FRAMEWORKS="$STAGED_APP/Contents/Frameworks"
[[ -x "$MAIN_EXE" ]] || { echo "staged main executable missing" >&2; exit 4; }
[[ "$(lipo -archs "$MAIN_EXE")" == "arm64" ]] || {
  echo "staged main executable is not arm64-only" >&2
  exit 4
}

# The experimental link records the dylib ID verbatim; anything else means
# the feature did not link and the bundle must not ship as PyroWave-capable.
otool -L "$MAIN_EXE" | grep -Fq "$DYLIB_ID" || {
  echo "staged binary does not reference $DYLIB_ID; refusing" >&2
  exit 4
}

mkdir -p "$FRAMEWORKS"
cp -pL "$METAL_BUILD/$DYLIB_BASENAME" "$FRAMEWORKS/$DYLIB_BASENAME"
[[ "$(lipo -archs "$FRAMEWORKS/$DYLIB_BASENAME")" == "arm64" ]] || {
  echo "bundled dylib is not arm64-only" >&2
  exit 4
}

# SMALLEST relocatable linkage: one name change to an absolute-free
# @loader_path reference. A longer replacement needs free Mach-O header
# space; failure here is explicit and never bypassed.
install_name_tool -change "$DYLIB_ID" "$RELOCATED" "$MAIN_EXE" || {
  echo "install_name_tool -change failed (Mach-O header space?); refusing to ship" >&2
  exit 4
}

# Only exact temporary-build-dir rpaths are removed, on this staged main
# binary alone. Anything else is left untouched.
while IFS= read -r rpath; do
  [[ -n "$rpath" ]] || continue
  if [[ "$rpath" == "$METAL_BUILD" ]]; then
    install_name_tool -delete_rpath "$rpath" "$MAIN_EXE" || {
      echo "failed deleting build rpath; refusing to ship" >&2
      exit 4
    }
  fi
done < <(otool -l "$MAIN_EXE" | awk '/cmd LC_RPATH/{getline; getline; print $2}')

# Absolute-free verification: no build-tree paths, no leftover @rpath ref.
otool -L "$MAIN_EXE" | grep -Fq "$RELOCATED" || {
  echo "relocated dylib reference missing after -change" >&2
  exit 4
}
if otool -L "$MAIN_EXE" | grep -F -e "$DYLIB_ID" -e "$METAL_BUILD" -e "$SRC" | grep -q .; then
  echo "staged binary still references build paths; refusing to ship" >&2
  exit 4
fi

# MIT license travels with the bundle (upstream LICENSE).
cp -p "$SRC/LICENSE" "$STAGED_APP/Contents/Resources/PyroWave-LICENSE.txt"

# Local-integrity ad-hoc signatures only. Existing entitlements (none
# expected on --no-sign output) are preserved verbatim when present.
# (Written as a function: expanding an empty array with "${arr[@]}" is an
# unbound-variable error under set -u on the macOS system bash 3.2.)
adhoc_sign() {
  local target="$1"
  local ent="$TMP/entitlements.plist"
  if codesign -d --entitlements :- "$target" >"$ent" 2>/dev/null \
    && grep -q "<key>" "$ent"; then
    codesign --force --sign - --entitlements "$ent" "$target" || {
      echo "ad-hoc sign of $target blocked; refusing to ship" >&2
      exit 4
    }
  else
    codesign --force --sign - "$target" || {
      echo "ad-hoc sign of $target blocked; refusing to ship" >&2
      exit 4
    }
  fi
}
adhoc_sign "$FRAMEWORKS/$DYLIB_BASENAME"
adhoc_sign "$MAIN_EXE"
codesign --verify "$FRAMEWORKS/$DYLIB_BASENAME" || {
  echo "bundled dylib failed verify after sign" >&2
  exit 4
}
codesign --verify "$MAIN_EXE" || {
  echo "main executable failed verify after sign" >&2
  exit 4
}

[[ -x "$STAGED_APP/Contents/MacOS/goDrinking-video" ]] || {
  echo "staged helper missing or not executable" >&2
  exit 4
}
if ! mkdir "$OUTPUT" 2>/dev/null; then
  echo "output path appeared during build; refusing to overwrite: $OUTPUT" >&2
  exit 2
fi
OUTPUT_OWNED=1
ditto "$STAGED_APP" "$OUTPUT"
[[ -x "$OUTPUT/Contents/MacOS/goDrinking" && -x "$OUTPUT/Contents/MacOS/goDrinking-video" ]] || {
  echo "published local app failed executable validation" >&2; exit 4;
}
otool -L "$OUTPUT/Contents/MacOS/goDrinking" | grep -Fq "$RELOCATED" || {
  echo "published app lost relocated dylib reference" >&2; exit 4;
}
OUTPUT_OWNED=0
rm -rf "$OUTPUT_STAGE"
OUTPUT_STAGE=""
echo "local-pyrowave: bundle=$OUTPUT"
echo "local-pyrowave: verified arm64 goDrinking + goDrinking-video + Frameworks/$DYLIB_BASENAME ($RELOCATED)"
echo "local-pyrowave: unsigned/ad-hoc experimental local artifact only; MIT LICENSE bundled; no feature, routing, or performance claims"
