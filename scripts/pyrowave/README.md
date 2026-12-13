# Standalone PyroWave Metal adapter check

This is a local, non-app-linked check for the reusable adapter in
`platform-macos/src/pyrowave/`. It neither downloads nor installs dependencies,
changes global configuration, nor copies upstream source into this repository.

Use macOS with Apple's Metal toolchain, CMake, and a **clean** local checkout of
the pinned MIT upstream source:

```sh
scripts/pyrowave/adapter_smoke.sh --src /path/to/pyrowave
```

The command verifies revision `a32b05e03d70826b19d4d11ff74fe166ed74371b`
and a clean working tree, builds that checkout's `metal/` library inside a
temporary directory, compiles the adapter and test against that library, then
removes the temporary build. The test checks upstream ABI version 1.0.0,
multi-frame roundtrips at 128x128 and 256x128, two 1920x1080 frames, nonconstant
I420 readback, budget rejection, and malformed/truncated/overlapping packet
extents. The 1080p exercise is a correctness check, not a benchmark or FPS
claim. No application integration or transport behavior is tested.

The adapter context is thread-confined; callers must serialize operations on a
context. It is configured for fixed even dimensions from 32x32 through
1920x1080 and a per-frame bit budget of at most 8 MiB. Packetization asks the
codec to target 1024-byte packets, but upstream explicitly does not make that a
hard packet/MTU limit: individual coded blocks can exceed the target. This
adapter adds no wire format, packet fragmentation, negotiation, or UI.

## Metal → WebRTC → Metal

```sh
scripts/pyrowave/webrtc_smoke.sh /path/to/pyrowave
```

This separate probe also requires Rust and the project's Cargo dependencies.
It uses two native WebRTC peers on loopback without public STUN. Four changing
128×128 I420 frames go through the Metal encoder, private RTP fragmentation,
reassembly and the Metal decoder. It checks the decoded pixels, not just
negotiation. It does not exercise the app's codec selector, a VPN, or
real-time performance.
