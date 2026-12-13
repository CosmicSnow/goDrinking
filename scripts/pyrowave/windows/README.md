# PyroWave Windows native smoke

`run-smoke.ps1` is a verification command for an already-prepared Windows x64
MSVC checkout. It does not clone, fetch, update, install, or modify source or
dependencies. It configures a fresh output directory, builds only the upstream
standalone shared C API, device validator, and C API test, then runs the
upstream `pyrowave-device-validation --roundtrip` and `pyrowave-c-test`.
Interop-import tests and external capture/interop paths are intentionally not
run.

## Prerequisites

- Native Windows x64 with Visual Studio 2022 C++ x64 tools.
- CMake 3.27 or newer and PowerShell 7 (`pwsh`).
- A Vulkan SDK/runtime visible to CMake and a Vulkan-capable GPU/driver with
  PyroWave's required encoder and decoder support. The validator's nonzero
  result is meaningful; missing Vulkan/device/codec support is a failure, not
  a skip.
- A pre-existing, clean PyroWave source checkout at
  `a32b05e03d70826b19d4d11ff74fe166ed74371b`, with `Granite/` at
  `53090429539bf3404250d18fe58db971f0907c04`. Granite's
  `third_party/volk` and `third_party/khronos/vulkan-headers` must be checked
  out at the exact gitlink commits recorded by that Granite revision.

The layout is `SourceRoot/CMakeLists.txt` and `SourceRoot/Granite/CMakeLists.txt`,
with Granite's two pinned dependencies under `SourceRoot/Granite/third_party`.
This follows the exact upstream `checkout_granite.sh` layout and top-level
`CMakeLists.txt`. The upstream helper itself performs fetch/clone/submodule
updates; **do not run it from this smoke command**. Prepare source and
dependencies separately, then leave them clean. The smoke command verifies
the expected commits, clean trees, and gitlink matches before configuring.
The only outer-checkout untracked entry tolerated is the separate `Granite/`
checkout created by that helper.

## Run

```powershell
pwsh -NoProfile -File .\scripts\pyrowave\windows\run-smoke.ps1 `
  -SourceRoot 'D:\src\pyrowave'
```

The script creates a unique child under `%TEMP%\golive-pyrowave-windows` and
preserves it for inspection. A custom output parent can be passed with
`-OutputParent`. It fails for wrong pins, dirty source, absent submodules,
CMake/configure/build failures, missing expected executables, or nonzero test
exit codes. The standalone CMake project creates the `pyrowave-shared`,
`pyrowave-device-validation`, and `pyrowave-c-test` targets. With Visual Studio,
the runtime DLL and executables are normally under `build\Release`; the import
`.lib` is emitted in the corresponding configuration's archive output (also
normally `build\Release`). CMake's versioned DLL naming may vary by generator;
use the actual generated filenames. Keep the DLL beside any consumer executable
or otherwise on its DLL search path.

## What this establishes—and does not

The upstream `--roundtrip` check performs an in-process CPU-buffer encode,
packetize, decode, and pixel comparison on the selected Vulkan device. The C
API executable exercises upstream API validation. This establishes only that
the tested Windows machine's local build/device path passed those tests.
It does **not** prove macOS↔Windows interoperability, cross-vendor behavior,
shipping reliability, or external-handle import. A later interop gate should
use fixed 640×360 Mac↔Windows bitstream fixtures in both directions; matching
one GPU or running this local roundtrip is not a substitute.

## Repository adapter ABI roundtrip

After `run-smoke.ps1` succeeds, a separate caller can validate the repository's
actual scalar bridge rather than only upstream's direct C API:

```powershell
pwsh -NoProfile -File .\scripts\pyrowave\windows\run-adapter-smoke.ps1 `
  -SourceRoot 'D:\src\pyrowave' `
  -BuildRoot "$env:TEMP\golive-pyrowave-windows\smoke-<id>" `
  -PyroWaveDll 'D:\...\build\Release\libpyrowave-shared-1.dll' `
  -PyroWaveImportLibrary 'D:\...\build\Release\libpyrowave-shared.lib' `
  -VulkanSdkRoot $env:VULKAN_SDK
```

The build root must be the preserved output of the pinned upstream smoke, and
both explicitly supplied PyroWave binaries must come from that build. The
caller runs the actual `glv_pyro_*` ABI on bounded deterministic 640×360 I420,
checks packet extents and decoded output, and includes pre-device invalid-config
checks. See `adapter-smoke/README.md` for prerequisites, local DLL staging, and
evidence limits. This requires Windows x64 plus a working Vulkan loader/device;
it does not establish capture-GPU matching or cross-backend wire compatibility.

No upstream code is copied into this directory; the smoke script invokes the
pre-existing pinned source tree without edits.

## Verification status

On macOS, only static inspection/help parsing is appropriate; no Windows
configure, compile, Vulkan execution, or hardware claim can be made here. The
script has not been run on native Windows unless a separate validation report
records the machine, GPU/driver, exact pins, and command output.
