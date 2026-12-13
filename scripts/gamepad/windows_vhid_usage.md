# `windows_vhid_*` helpers: libvirtualhid Xbox Series gamepad lane

Scripts for the optional, unintegrated Windows gamepad lane
(`platform-windows/src/gamepad_lvh/`). No builds, no installs, no network,
no driver contact — static checks and documentation only.

## Intended lifecycle (when the app lane wires this up)

1. **Owning user action only.** The shell creates a runtime
   (`lvh_gp_runtime_create`) and one Xbox Series slot
   (`lvh_gp_slot_create_xbox_series`) in direct response to the user
   enabling the controller. Never at startup, never speculatively.
2. **Availability first.** `lvh_gp_probe_available` reports whether a
   functional gamepad backend exists. It creates no device and makes no
   license calls; a `0` answer means "do not proceed on this host".
   A `1` answer is *not* proof of a licensed broker or installed driver —
   creation still fails closed (`UNAVAILABLE` / `NOT_LICENSED`) without them.
3. **Submit mapped states.** Convert core `ControllerState`
   (17 buttons / 4 axes / 2 triggers) to `LvhGpInput` and call
   `lvh_gp_slot_submit`. Out-of-contract snapshots are rejected
   (`INVALID_ARG`); the shim never clamps silently.
4. **Shutdown neutral-first.** `lvh_gp_slot_close` submits neutral then
   closes (idempotent); `lvh_gp_slot_destroy` closes-if-open then frees;
   `lvh_gp_runtime_destroy` closes all owned slots before the backend.
   Dropping a live session must follow the same order.

## What this lane never does

- No device without an explicit user gesture; no keyboard/mouse/touch paths.
- No license reads, validation, activation, keys, or plan checks.
- No admin, no installs, no `LoadLibrary`/guessed install paths, no
  broker/driver/MSI contact of any kind.
- No upstream message strings across the ABI (typed `LvhGpStatus` only);
  no logging of endpoints, states, or secrets.
- No claim of an active driver, a working device, or license state without
  native Windows + the already-installed, licensed broker package.

## Verification available on any host

```
# 1. Mapping + lifecycle mock (real assertions, runs natively):
clang++ -std=c++17 -Wall -Wextra -I. test_map.cpp -o /tmp/lvh_map_test && /tmp/lvh_map_test

# 2. Static contract (this directory, stdlib only):
python3 scripts/gamepad/windows_vhid_contract_test.py

# 3. Type-check against the real pinned SDK (needs the tag tarball in /tmp,
#    read-only; see lane README for the exact commands):
clang++ -std=c++17 -fsyntax-only -I<sdk>/src/include -I. lvh_gamepad_shim.cpp
```
