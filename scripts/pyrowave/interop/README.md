# PyroWave I420 packet fixtures

This small offline CLI exercises the existing `golive-platform::pyrowave`
`Backend`/`Encoder`/`Decoder` contract using
the selected native lab backend. It is a fixture/evidence tool,
not a network protocol or product capability. It does not change the shared
ABI or app/platform crates.

## Build and run on macOS

Requires the already-built pinned MIT Metal adapter include and dylib; it does
not fetch or install anything. The adapter `build.rs` consumes these paths.
Set the target directory to an existing scratch/cache location so Cargo
artifacts do not enter this source tree:

```sh
export PYROWAVE_METAL_INCLUDE=/path/to/pinned/pyrowave/metal
export PYROWAVE_METAL_LIB_DIR=/path/to/pinned/metal-build/metal
export DYLD_LIBRARY_PATH="$PYROWAVE_METAL_LIB_DIR${DYLD_LIBRARY_PATH:+:$DYLD_LIBRARY_PATH}"
export CARGO_TARGET_DIR=/path/to/scratch/cargo-target

cargo test --locked --offline --manifest-path scripts/pyrowave/interop/Cargo.toml
cargo run --offline --manifest-path scripts/pyrowave/interop/Cargo.toml -- \
  roundtrip /path/to/new/macos-640x360.glvpw
cargo run --offline --manifest-path scripts/pyrowave/interop/Cargo.toml -- \
  verify /path/to/macos-640x360.glvpw
```

`roundtrip` encodes one deterministic 640×360 packed-I420 frame, creates a new
fixture file without overwriting, reads that file back, decodes it through the
same backend, and checks mean absolute error. `export` only creates the file;
`verify` imports any compatible fixture and decodes it on the selected backend.
Both use create-new/no-overwrite semantics for output. The app v1 per-frame
encoded budget is 96 KiB.

`proof` is a self-contained native check with no fixture I/O: it exercises
the four allowlisted profile tuples from `core/src/pyrowave_profile.rs`
(640×360 and 960×540 at 15/30 fps, width-keyed 96/144 KiB budgets, 90 kHz
timestamp steps) through the same `Backend`/`Encoder`/`Decoder` contract,
three changing desktop-relevant I420 patterns × three steps each (36 samples).
Every sample must fit its contract budget (an over-budget sample is a strict
typed `OverBudget` design-gate failure, never a reason to stretch a budget
here), decode to the exact packed size, hold fixture-v1 MAE tolerances
(Y ≤ 18, U ≤ 24, V ≤ 24), and preserve non-constant luma. The fps values only
select the reported timestamp step; the printed wall-clock sums are
single-threaded observations, not a benchmark and not a frame-rate claim.
Exit codes: 0 pass, 10 config/create, 11 over-budget, 12 decode/frame,
13 quality, 14 empty/weak output.

## Windows native lab mode

Windows mode reuses, by path inclusion, the existing
`platform-windows/src/pyrowave/mod.rs` Rust adapter and compiles its existing
`bridge.cpp`/`abi.h`; it does not copy or reimplement the ABI/parser. It is an
opt-in standalone CLI feature, not platform crate registration:

```powershell
$env:PYROWAVE_WINDOWS_SOURCE = 'D:\trusted\pyrowave-a32b05e'
$env:PYROWAVE_WINDOWS_LIB_DIR = 'D:\trusted\pyrowave-build\Release'
$env:PYROWAVE_WINDOWS_DLL = 'D:\trusted\pyrowave-build\Release\libpyrowave-shared-1.dll'
$env:VULKAN_SDK = 'C:\VulkanSDK\<version>'
$env:CARGO_TARGET_DIR = "$env:TEMP\golive-pyrowave-fixtures-target"

cargo test --locked --offline --no-default-features --features windows-backend `
  --manifest-path scripts/pyrowave/interop/Cargo.toml
cargo run --locked --offline --no-default-features --features windows-backend `
  --manifest-path scripts/pyrowave/interop/Cargo.toml -- verify `
  D:\fixtures\macos-640x360.glvpw
cargo run --locked --offline --no-default-features --features windows-backend `
  --manifest-path scripts/pyrowave/interop/Cargo.toml -- export `
  D:\fixtures\windows-640x360.glvpw
```

Prerequisites are Windows x64 MSVC, a locally provisioned Vulkan SDK, a trusted
PyroWave checkout exactly at `a32b05e03d70826b19d4d11ff74fe166ed74371b`, and
the matching x64 MSVC `libpyrowave-shared.lib` in the explicitly selected
`PYROWAVE_WINDOWS_LIB_DIR`. The matching
`libpyrowave-shared-1.dll` must be explicitly selected by
`PYROWAVE_WINDOWS_DLL` and staged beside the resulting CLI executable (or a
Windows loader-approved application-local location) before running. The
build does not copy it, search arbitrary directories, mutate PATH, download
anything, or probe guessed DLL names. The user selects trusted native artifacts
explicitly. `build.rs` verifies the source revision/header, bridge and ABI
files, Vulkan header, import library, and exact DLL filename before compiling.

For the inverse native validation later, copy a Windows-exported fixture to a
Mac with the existing Metal environment above and run the Mac `verify` command.
For Mac→Windows, run Windows `verify` on the Metal-exported fixture above. For
Windows→Mac, run Windows `export`, then Mac `verify`. These are test artifacts,
not durable compatibility certification; report GPU, driver, upstream revision,
and command output separately. Neither cross-direction has been claimed here.
The default `macos-backend` and opt-in `windows-backend` are mutually exclusive;
Windows mode fails closed on non-Windows/MSVC/x64 targets.

## Fixture v1 (`.glvpw`)

All integers are unsigned little-endian. Fixed header is 36 bytes:

| Offset | Bytes | Field |
|---|---:|---|
| 0 | 8 | ASCII magic `GLVPW420` |
| 8 | 2 | version = 1 |
| 10 | 2 | header length = 36 |
| 12 | 4 | width = 640 |
| 16 | 4 | height = 360 |
| 20 | 4 | frame budget = 98304 |
| 24 | 4 | packet count |
| 28 | 4 | total encoded payload bytes |
| 32 | 4 | reserved = 0 |

The header is followed by exactly `packet_count` records, each `u32
packet_length` followed by those encoded packet bytes. No alignment/padding or
trailing bytes are permitted. Packets are nonempty; count is 1..=8192; summed
payload is 1..=98304; total file size is bounded before input is read; config,
declared total, individual lengths, truncation, and trailing data are checked
before decoder creation. This format carries only the codec packet batch and
fixed config—not the source pixels. The verifier reconstructs the deterministic
source solely for its quality check.

Quality check uses integer-truncated per-plane mean absolute pixel error:
Y <= 18, U <= 24, V <= 24. It is a repeatable smoke threshold, not a visual
quality certification.

The format is intended for later Windows-produced packet fixtures to be
imported and verified by this Mac CLI, once the Windows adapter is available.
The inverse direction requires equivalent fixture support on Windows. Neither
this same-machine roundtrip nor one GPU proves Mac↔Windows interoperability.
The next interop gate should exchange fixed 640×360 fixture files in both
directions and record backend/device/driver provenance separately. No binary
fixture is committed.
