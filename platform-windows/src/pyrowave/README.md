# Windows PyroWave buffer adapter (experimental)

This adapter can be built only with the default-off
`golive-platform-windows/pyrowave-experimental` feature on Windows x64 MSVC.
It is a lab backend, not a product capability; default builds do not compile
or link it. The build requires explicit trusted paths and does not fetch,
install, search PATH, or probe arbitrary locations:

- pin the clean upstream MIT checkout at
  `a32b05e03d70826b19d4d11ff74fe166ed74371b`;
- set `PYROWAVE_WINDOWS_SOURCE` to that checkout;
- set `PYROWAVE_WINDOWS_VULKAN_INCLUDE_DIR` to the selected include root
  containing `vulkan/vulkan.h`;
- set `PYROWAVE_WINDOWS_LIB` to its `libpyrowave-shared.lib` and
  `PYROWAVE_WINDOWS_DLL` to the matching `libpyrowave-shared-1.dll`, staged
  together in the same explicit directory.

The shim is compiled with the cached `cc` crate/MSVC toolchain. The crate
exports `golive_platform_windows::pyrowave_backend()` only when this feature is
enabled on Windows; an app may import it once the separate app integration,
DLL staging policy, and validation are approved. No app integration or codec
selection is included here.

The bridge uses upstream `pyrowave_create_default_device`, which internally
initializes the Vulkan loader and enumerates physical devices, selecting the
first one that successfully initializes. It does not take a D3D/DXGI device,
does not match the capture adapter/LUID, and may use a different GPU than
capture. The CPU-buffer API still performs codec work on that selected GPU.
This is an explicit initial policy, not a verified Windows loader/runtime
policy: runtime proof of loader discovery, device selection, codec feature
support, and behavior is required before registration. A status other than
`PYROWAVE_SUCCESS` or a success with a null device fails closed; partially
returned handles are destroyed by context RAII. No arbitrary DLL probing,
capture, Vulkan handles in Rust, or CPU/H264 fallback is introduced.

The C boundary is a scalar status plus bounded pointers/lengths and `size_t`
packet extents. Native enums and C++ exceptions do not cross it. The bridge
reuses native packet-record storage; Rust reuses byte/plane scratch storage and
copies each exact packet or packed decoded frame to the portable contract.
Packet intervals are required to be nonempty, contiguous, in-range, and within
the frame budget before any packets are published or decoded.

No native Windows build or Vulkan-driver execution has been performed here.
Before use, run the upstream Windows smoke and repository adapter smoke
documented in `scripts/pyrowave/windows/README.md`, then perform native Windows
x64 MSVC build/link validation and codec roundtrip on supported hardware.
Those checks do not establish capture-GPU matching or cross-platform bitstream
compatibility.
