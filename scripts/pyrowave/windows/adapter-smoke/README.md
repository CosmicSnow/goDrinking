# Adapter ABI native roundtrip

This probe compiles the repository's existing Windows scalar C ABI bridge and
a small C++ caller against the pinned upstream PyroWave import library. It is
separate from the upstream device validator: it exercises
`glv_pyro_create/encode/decode/destroy`, packet extent validation, and decoded
pixel sanity through the adapter itself.

Run only after the existing native prerequisites and upstream smoke succeed:

```powershell
pwsh -NoProfile -File .\scripts\pyrowave\windows\run-adapter-smoke.ps1 `
  -SourceRoot 'D:\src\pyrowave' `
  -BuildRoot "$env:TEMP\golive-pyrowave-windows\smoke-<id>" `
  -PyroWaveDll 'D:\...\build\Release\libpyrowave-shared-1.dll' `
  -PyroWaveImportLibrary 'D:\...\build\Release\libpyrowave-shared.lib' `
  -VulkanSdkRoot $env:VULKAN_SDK
```

Use the actual DLL and matching configuration import library emitted by the
existing build. The runner verifies the PyroWave source revision and constrains
both native artifacts to the supplied build root. It stages only that DLL and
the explicitly selected SDK `Bin/vulkan-1.dll` beside the caller; child `PATH`
is limited to that stage plus Windows `System32`. The runner does not fetch,
install, copy from arbitrary search paths, modify the existing upstream smoke,
or alter the user environment after completion.

The caller first checks invalid dimensions/budget/null output rejection
without device creation, then creates a 640×360 I420 context with a 96 KiB
frame budget, fills deterministic distinct Y/U/V gradients, encodes, validates
nonempty contiguous packet extents, decodes, and checks all planes for
variation and bounded mean absolute error. `glv_pyro_decode` internally gates
decode readiness; any incomplete-frame status fails the test. This is a native
GPU/driver test and must be run on Windows x64 with the pinned build and a
working Vulkan loader/device supporting the upstream codec.

Passing establishes only this machine's adapter ABI roundtrip. It is not
cross-vendor, capture-adapter/LUID matching, app integration, shipping
reliability, or macOS↔Windows interoperability evidence. No Windows runtime
execution has been performed from non-Windows hosts.
