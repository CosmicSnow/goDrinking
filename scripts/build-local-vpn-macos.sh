#!/bin/bash
# Build a local-only macOS .app for VPN testing after the caller's integrated
# checks pass. No publishing, signing identities, notarization, network
# downloads (Cargo is offline), or privileged actions; no npm install/tests.
set -euo pipefail

usage() {
  echo "usage: $0 [--output /absolute/or/relative/fresh/path/goDrinking.app]"
}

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
    *)
      usage >&2
      exit 2
      ;;
  esac
done

[[ "$(uname -s)" == "Darwin" ]] || {
  echo "local VPN app build requires macOS" >&2
  exit 2
}
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="$ROOT/app"
for cmd in node npm python3 ditto cargo rustc cmake clang++; do
  command -v "$cmd" >/dev/null 2>&1 || {
    echo "missing required tool: $cmd" >&2
    exit 2
  }
done
HOST_TRIPLE="$(cd "$APP" && rustc -vV | awk '/^host:/ { print $2 }')"
[[ "$HOST_TRIPLE" == "aarch64-apple-darwin" || "$HOST_TRIPLE" == "x86_64-apple-darwin" ]] || {
  echo "unsupported macOS host triple: ${HOST_TRIPLE:-unknown}" >&2
  exit 2
}
VERSION="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$ROOT/package.json")"
if [[ -z "$OUTPUT" ]]; then
  OUTPUT="$ROOT/e2e-artifacts/goDrinking-local-vpn-$VERSION-$HOST_TRIPLE.app"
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
CARGO_TARGET_DIR="${LOCAL_VPN_CARGO_TARGET_DIR:-$APP/target}"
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
  echo "set LOCAL_VPN_CARGO_TARGET_DIR to a separate prewarmed Cargo target cache" >&2
  exit 2
}

TMP="$(mktemp -d "${TMPDIR:-/tmp}/golive-local-vpn.XXXXXX")"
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
SIDECAR_DIR="$(mktemp -d "$APP/target/release/sidecars/local-vpn.XXXXXX")"
SIDECAR_BASE="$SIDECAR_DIR/goDrinking-video"
SIDECAR_REL="${SIDECAR_BASE#"$APP/"}"
OUTPUT_STAGE="$(mktemp -d "$OUTPUT_PARENT/.local-vpn-stage.XXXXXX")"

echo "local-vpn: building fresh web frontend"
npm --prefix "$APP/web" run build

echo "local-vpn: building golive-video helper for $HOST_TRIPLE"
(cd "$APP" && CARGO_TARGET_DIR="$CARGO_TARGET_DIR" CARGO_NET_OFFLINE=true \
  CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo build --release --locked \
  --bin golive-video --features video-helper-bin)
install -m 755 "$CARGO_TARGET_DIR/release/golive-video" "$SIDECAR_BASE-$HOST_TRIPLE"

python3 - "$TMP/tauri-config.json" "$SIDECAR_REL" <<'PY'
import json, sys
with open(sys.argv[1], "w", encoding="utf-8") as config:
    json.dump({"bundle": {"externalBin": [sys.argv[2]]}}, config)
PY

# Keep feature selection explicit: this script does not infer or enable
# experimental application features. --no-sign disables identity-based signing.
echo "local-vpn: bundling local unsigned .app (no publish/notarize)"
(cd "$APP" && CARGO_TARGET_DIR="$CARGO_TARGET_DIR" CARGO_NET_OFFLINE=true \
  CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo tauri build \
  --bundles app --no-sign --ci \
  --config "$TMP/tauri-config.json" -- --locked)

BUNDLE="$TAURI_BUNDLE"
MAIN="$BUNDLE/Contents/MacOS/goDrinking"
HELPER="$BUNDLE/Contents/MacOS/goDrinking-video"
[[ -d "$BUNDLE" ]] || { echo "expected app bundle missing: $BUNDLE" >&2; exit 4; }
[[ -x "$MAIN" ]] || { echo "bundle main executable missing or not executable" >&2; exit 4; }
[[ -x "$HELPER" ]] || { echo "bundle helper missing or not executable" >&2; exit 4; }

# Copy into a fresh staging directory in the output parent, validate that
# staged bundle, then atomically claim the final name with mkdir (exclusive).
STAGED_APP="$OUTPUT_STAGE/goDrinking.app"
ditto "$BUNDLE" "$STAGED_APP"
[[ -x "$STAGED_APP/Contents/MacOS/goDrinking" ]] || {
  echo "staged app main executable missing or not executable" >&2; exit 4;
}
[[ -x "$STAGED_APP/Contents/MacOS/goDrinking-video" ]] || {
  echo "staged app helper missing or not executable" >&2; exit 4;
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
OUTPUT_OWNED=0
rm -rf "$OUTPUT_STAGE"
OUTPUT_STAGE=""
echo "local-vpn: bundle=$OUTPUT"
echo "local-vpn: verified executables goDrinking and goDrinking-video"
echo "local-vpn: unsigned local test artifact only; no VPN routing or feature claims"
