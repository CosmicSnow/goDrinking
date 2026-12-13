# Experimental PyroWave macOS packaging (local only)

`scripts/build-local-pyrowave-macos.sh` builds a self-contained experimental
arm64 `.app` with the native PyroWave Metal dylib in `Contents/Frameworks`,
for later two-Mac loopback trials. It mirrors
`scripts/build-local-vpn-macos.sh` (fresh-never-overwrite outputs, web build
first, branded `golive-video` helper sidecar, offline+locked Cargo,
`--bundles app --no-sign --ci`, atomic publish via `mkdir`, no developer
identity, no notarization, no uploads/installs) with these deliberate
differences: arm64-only refusal, required explicit pinned clean upstream
source (`a32b05e03d70826b19d4d11ff74fe166ed74371b`), `--features
pyrowave-experimental`, separate default output name
(`goDrinking-local-pyrowave-exp-<version>-<triple>.app`), and the
Frameworks relocation below.

## Audited linkage (measured, not assumed)

Lab library
`/private/var/folders/x6/vj1j3fnn2bxgzwnwvhdddhq40000gn/T/opencode/pyrowave-guarded-build/metal/`:

- `libpyrowave-metal.1.0.0.dylib` (real file) + `libpyrowave-metal.1.dylib` +
  `libpyrowave-metal.dylib` symlinks; `lipo -archs` = **arm64**.
- `LC_ID_DYLIB` = `@rpath/libpyrowave-metal.1.dylib`; no `LC_RPATH` in the
  dylib; remaining deps are system-only (`IOSurface`, `Metal`,
  `Foundation`, `libobjc`, `libc++`, `libSystem`, `CoreFoundation`).
- Consumer probe (`target/debug/pyrowave-webrtc-probe`, arm64, no `LC_RPATH`)
  records the ID verbatim: `@rpath/libpyrowave-metal.1.dylib`. At lab time
  it resolved via `DYLD_LIBRARY_PATH`; the bundle must not rely on that.

Relocation (smallest possible, script-enforced):

1. Copy real dylib bytes as `Contents/Frameworks/libpyrowave-metal.1.dylib`
   (`cp -pL`, dereferences the `.1` symlink), verify arm64 + `otool -D`.
2. Exactly one `install_name_tool -change
   @rpath/libpyrowave-metal.1.dylib
   @loader_path/../Frameworks/libpyrowave-metal.1.dylib` on the staged main
   binary. No rpath is added. Only exact temporary-build-dir rpaths are
   deleted, on the staged main binary alone.
3. Verify: new ref present, no `@rpath/libpyrowave-metal`, no absolute
   build-tree paths in `otool -L`.
4. Copy upstream `LICENSE` (MIT) to
   `Contents/Resources/PyroWave-LICENSE.txt`.
5. Ad-hoc `codesign --force --sign -` dylib then main (inner first);
   existing entitlements preserved verbatim when present, otherwise plain
   ad-hoc (`codesign -d --entitlements :-` shows none on `--no-sign`
   output). `codesign --verify` both.

Any step failing exits 4 with an explicit reason — including a longer
replacement string not fitting the Mach-O header, or a blocked signer.
Nothing is bypassed, and surgery happens only on the staged copy, never on
the Tauri build output or any prior bundle.

No hidden env for the end user: `PYROWAVE_METAL_*` are build-time only;
the staged binary is verified absolute-free, so `@loader_path` resolves
with a clean environment.

## Tested

- `bash -n` under both login bash 5.2 and `/bin/bash` 3.2 (script avoids
  empty-array expansion, which is fatal under `set -u` on 3.2); usage paths
  return 2 without side effects (try `--help` / no args — read-only).
- `otool -L` / `-D` / `-l` / `lipo -archs` reads above, taken directly from
  the existing lab library and probe binary (nothing mutated).
- Throwaway toy Mach-O in `/tmp` (deleted after): dylib with
  `@rpath` ID + consumer exe, `-change` to a **longer**
  `@loader_path/../Frameworks/...` reference, verified via `otool -L`;
  binary runs with a clean environment (no `DYLD_*`); ad-hoc sign +
  `codesign --verify` pass. This proves the exact mechanism, including
  header growth for a longer replacement on a fresh binary.
- Upstream `LICENSE` head confirms MIT grant text.

## Explicitly unverified (bundle build NOT run)

- The full scripted run: Tauri bundle build, staged `-change`, ad-hoc
  sign, staged/published validation. Runs only after the native/UI
  writers' tests gate the actual bundle build (their lane owns app+UI).
- Header space on the real `goDrinking` main binary for the 32→52-char
  replacement (script exits 4 explicitly if it does not fit).
- Two-Mac behavior, Gatekeeper/assessment posture (ad-hoc only by design),
  and any performance characteristics — no claims made.
- `x86_64` hosts are refused by the script (arm64 local only).
