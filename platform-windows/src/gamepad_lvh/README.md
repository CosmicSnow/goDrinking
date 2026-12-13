# Windows gamepad lane (`gamepad_lvh`) — Xbox Series via libvirtualhid

Optional, default-off lane: a compact C ABI shim that can own **one kind**
of virtual device — a standard **Xbox Series** gamepad — through the
upstream `lvh::Runtime` API. The Rust wrapper is available only with
`gamepad-lvh-experimental`; it does not activate devices automatically.
`Runtime::create_xbox_series` is the explicit potentially device-creating
call. No app/product hookup is present.

## Explicit build prerequisites

The default build is a no-op for this lane and invokes no native tools. On
Windows/MSVC, opt-in linking requires the caller to have independently built
the shim against the pinned public SDK, then provide:

- `LVH_GAMEPAD_LVH_INCLUDE_DIR`: root containing
  `libvirtualhid/libvirtualhid.hpp` and `libvirtualhid/profiles.hpp` from
  `v2026.914.1218.10` public MIT SDK headers.
- `LVH_GAMEPAD_LVH_LIB_DIR`: directory containing the caller-built
  `golive_lvh_gamepad_shim.lib`, compiled for the same target/toolchain and
  with `src/gamepad_lvh/lvh_gamepad_abi.h` / `lvh_gamepad_shim.cpp`.

The build script verifies those paths and links that exact static library. It
does not compile C++, download or install the SDK, search runtime names, or
bundle a library. Other Windows toolchains deliberately fail the feature
build; non-Windows builds expose `Unsupported` and never link native code.
No compatible caller-built MSVC artifact is supplied or asserted here.

## Pinned upstream (verified, read-only)

- Repo: `https://github.com/LizardByte/libvirtualhid`
- Tag: `v2026.914.1218.10` (release id 388383156,
  commit `53e1a949fc0784af716b782ddfa6c647cafd1f05`).
- Verified 2026-12-05 by downloading the tag tarball to a **disposable**
  directory outside this repo (`/tmp`, never copied in) and reading:
  - `LICENSES/license-map.md`: cross-platform library source, **public
    headers**, non-driver backends, examples, tests, build scripts and docs
    are **MIT** (`LICENSES/MIT.md`, © 2026 LizardByte). This lane uses
    **only** the MIT public SDK headers under `src/include/libvirtualhid/`.
  - Source-available (`LicenseRef-LizardByte-SAL-1.0`), **not used here**:
    `src/platform/windows/driver/`, `src/platform/windows/broker/`,
    `src/platform/windows/shared/lvh_windows_broker_config.hpp`,
    `src/platform/windows/shared/lvh_windows_github_actions_evaluation.hpp`,
    and all generated driver/MSI artifacts. The SAL marker was confirmed
    in-file (`SPDX-License-Identifier: LicenseRef-LizardByte-SAL-1.0`).
  - No SAL file is included, copied, linked, or executed by this lane.
    `grep -rin 'broker\|driver/\|windows_license\|LoadLibrary\|license'`
    over this directory must stay clean except for documentation of the
    boundary (the contract test enforces this).

## Verified ABI facts (from the MIT SDK headers, same tag)

| Item | Declaration (verified) |
|---|---|
| Runtime create | `static std::unique_ptr<Runtime> Runtime::create(RuntimeOptions = {})` |
| Backend select | `RuntimeOptions::backend`, `BackendKind::{fake, platform_default}` |
| Capabilities | `capabilities()` → `BackendCapabilities{ supports_gamepad, requires_installed_driver, ... }` |
| Gamepad create | `create_gamepad(const DeviceProfile&) -> GamepadCreationResult{ status, gamepad }` |
| Xbox Series profile | `lvh::profiles::xbox_series() -> DeviceProfile` (only profile referenced) |
| Submit | `Gamepad::submit(const GamepadState&) -> OperationStatus` |
| Close / open | `Gamepad::close()`, `Gamepad::is_open()` (handle dtor also closes) |
| Buttons | `GamepadButton` enum ordinals **asserted in code**: a=0 b=1 x=2 y=3 back=4 start=5 guide=6 left_stick=7 right_stick=8 left_shoulder=9 right_shoulder=10 dpad_up=11 dpad_down=12 dpad_left=13 dpad_right=14 misc1=15 touchpad=16 paddle1..4=17..20 |
| State model | `GamepadState{ ButtonSet, Stick{float x,y}×2, float triggers, optional sensors/battery/touch }`; sensors/battery/touch are left disengaged |
| Status | `OperationStatus::{ok(), code()}`; `ErrorCode::{ ok, invalid_argument, backend_unavailable, device_closed, unsupported_profile, license_required, license_invalid, activation_limit_reached, network_unavailable, backend_failure }` |

Mechanical checks performed (macOS host, clang++, no Windows needed):

```
clang++ -std=c++17 -fsyntax-only -I<sdk>/src/include <sdk-headers>   # self-contained SDK ✓
clang++ -std=c++17 -fsyntax-only -I<sdk>/src/include -I. lvh_gamepad_shim.cpp        # non-Windows path ✓
sed 's/#ifdef _WIN32/#if 1/' lvh_gamepad_shim.cpp | clang++ -std=c++17 -fsyntax-only  # Windows branch ✓
clang++ -std=c++17 -Wall -Wextra -I. test_map.cpp -o /tmp/lvh_map_test && /tmp/lvh_map_test  # 70 checks ✓
python3 ../../../scripts/gamepad/windows_vhid_contract_test.py  # static contract ✓
```

Additionally: `src/core/runtime.cpp` and `src/core/gamepad_adapter.cpp`
contain **zero** license references, supporting the claim that constructing
a runtime and submitting input performs no license validation of its own
(the license service lives behind the Windows broker, which we never call).
Native Windows + an already-installed, licensed broker/driver package is
still **required at runtime** and is **not** asserted by this session.

## Files

| File | Role |
|---|---|
| `lvh_gamepad_abi.h` | C ABI: opaque runtime/slot, `LvhGpInput` (core layout), `LvhGpStatus`, create/submit/neutral/close/destroy/probe. No upstream includes. |
| `lvh_gamepad_map.h` | Pure mapping core→upstream (button table, axis/trigger scaling, LT/RT digital fold, hard-bounds rejection). No upstream includes; unit-tested natively. |
| `lvh_gamepad_lifecycle.h` | Header-only RAII slot guard: neutral-submit-before-close, idempotent close, no submit-after-close, drop-closes. Backend-agnostic; mock-tested. |
| `lvh_gamepad_shim.cpp` | RAII implementation over the real `lvh::Runtime`: presence probe (no device, no license calls), Xbox Series-only creation, sanitized status mapping, neutral-before-close ordering. Type-checked against the real SDK (see above). |
| `mod.rs` | Canonical raw-`c_int` ABI declarations plus safe, thread-confined Rust owner wrapper, portable status, and state bounds. Device creation remains an explicit caller action. |
| `test_map.cpp` | Native test: mapping + lifecycle mock (70 assertions, all passing here). |

## Core mapping (17 buttons → upstream ordinals)

Core bit: upstream — 0:a 1:b 2:x 3:y 4:left_shoulder(9) 5:right_shoulder(10)
6:LT-fold 7:RT-fold 8:back(4) 9:start(5) 10:left_stick(7) 11:right_stick(8)
12:dpad_up(11) 13:dpad_down(12) 14:dpad_left(13) 15:dpad_right(14) 16:guide(6).
Upstream misc1/touchpad/paddles are never set. Axes `[lx,ly,rx,ry]` map
linearly from int16 `[-32767,32767]` to float `[-1,1]` (no inversion — no
evidence for a flip; see assumptions). Triggers map from uint16
`[0,32767]` to `[0,1]`; a set LT/RT digital bit with zero analog reads as
full press, carried analog values are preserved exactly.

## Hard limits (what this lane will not do)

- No virtual device is created unless a caller explicitly calls the wrapper's
  `create_xbox_series`; that caller must enforce local consent.
- `lvh_gp_slot_create_xbox_series` is the only creator: no keyboard/mouse/
  touch/pen paths, no other profiles, no `fake` backend exposure.
- Availability probe: runtime create + capabilities read + destroy. No
  device creation, no license reads/validation/activation, no keys.
- Shutdown always submits neutral before close, then deletes; submit after
  close is refused; close is idempotent.
- Upstream message strings never cross the ABI (typed codes only); no
  endpoint/secret logging anywhere in this lane.
- No admin, no installs, no LoadLibrary-style dynamic loading, no guessed
  install names/paths, no broker/driver/MSI contact.
- No diagnostic may claim an active driver, a working device, or license
  state: those require native Windows + the licensed broker package, which
  this session does not have.

The opaque C pointers are private to the wrapper. A slot borrows its runtime,
so it cannot outlive the runtime; dropping a slot invokes the C shim's
slot-destroy exactly once (which removes it from runtime ownership), and
dropping the runtime lets the C shim destroy any residual slots before its
backend. `Rc` phantom ownership keeps both handles `!Send + !Sync`.
Native Windows linking, runtime behavior, licensing outcomes, and driver
recognition were not tested here. The existing C++ mapping/lifecycle test
remains separate from Rust wrapper tests.
