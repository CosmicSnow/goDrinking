# Windows-local LVH device smoke (independent hardware evidence)

Smallest runnable harness proving one Xbox Series virtual pad is visible to
other local processes through the reviewed project shim. Windows-only;
macOS hosts run static checks only (see "No action" below). Nothing here is
part of the app, linked by any crate, or ever run on anyone else's machine.

## Hard constraints (read first)

- Default run is **probe only**: `device_smoke.exe` with no args creates no
  device, requests no profile, calls no license API.
- Device creation needs **two explicit local acts**: the
  `--create-xbox-series` flag **and** `GOLIVE_LVH_SMOKE_CREATE=YES` in the
  same console. Anything else refuses (exit 1) and creates nothing.
- Exactly **one** slot, exactly the **Xbox Series** profile, known
  neutral/A-button patterns only, prompt RAII release (neutral, close,
  destroy). No keyboard/mouse/touch/pen paths exist.
- No license reads/validation/activation, no broker/driver/MSI contact, no
  installs, no `LoadLibrary`/guessed paths, no admin. The licensed broker +
  driver package is a **separate prerequisite you install yourself**; this
  harness never bundles, activates, or asserts it — it only reports the
  shim's typed `*_CODE` + fixed label (never a backend string).
- No synthetic OS input (`SendInput` etc.): the only input path is the
  shim submit of the documented patterns.
- x64 MSVC only (`_M_X64` enforced; build refuses non-x64 prompts).
- Physical pads: disconnect them when possible. XInput cannot tag a pad as
  virtual, so real-hardware confusion is excluded **procedurally**: BEFORE
  snapshot (no slot) vs AFTER snapshot (one slot, A-button pattern), and the
  delta must be exactly one pad carrying the pattern. If a physical pad is
  present, stop and identify pads manually in joy.cpl.

## Prerequisites (all local, all yours)

- Windows 10/11 x64, VS Build Tools MSVC, "x64 Native Tools Command Prompt".
- Shim static library you built **independently** per
  `platform-windows/src/gamepad_lvh/README.md`: pinned public SDK
  `v2026.914.1218.10` (`53e1a949fc0784af716b782ddfa6c647cafd1f05`),
  `golive_lvh_gamepad_shim.lib` (same toolchain/x64).
- Installed, licensed LizardByte broker + driver package (separate,
  never bundled/activated here). Without it, creation correctly reports
  `NOT_LICENSED`/`UNAVAILABLE` — that is a valid negative result.
- Lane header dir: repo `platform-windows\src\gamepad_lvh`
  (`lvh_gamepad_abi.h` only; no SDK includes needed to build this harness).

## Build (explicit inputs only, no downloads)

```bat
build.bat C:\path\to\repo\platform-windows\src\gamepad_lvh C:\path\to\caller-built-shim-lib [C:\path\to\out]
```

Produces `device_smoke.exe` + `visibility_check.exe` in the out dir.

## Run (exact sequence; do not reorder)

```bat
REM 1. Baseline: no virtual slot exists. Expect zero pads (or note any
REM    physical pads and stop — use joy.cpl manual identification instead).
visibility_check.exe
REM 2. Safe probe: creates nothing. Exit 0 = backend present, 3 = absent.
device_smoke.exe
REM 3. Create ONE slot with consent, hold 10 s for observation, auto-release.
set GOLIVE_LVH_SMOKE_CREATE=YES
device_smoke.exe --create-xbox-series --hold-seconds 10
REM 4. In a SECOND console during the hold: expect exactly one pad with A.
visibility_check.exe --expect-count 1 --expect-buttons 0x1000
REM    Manual independent proof: joy.cpl -> one controller, pressing A.
REM 5. After release: the pad must be gone.
visibility_check.exe --expect-count 0
```

Expected typed labels: `ok`, `invalid_argument`, `unavailable`,
`not_licensed`, `denied`, `closed`, `backend_failure`, `unsupported`.
Exit codes (`device_smoke`): 0 full cycle · 1 usage/consent ·
2 probe failure · 3 backend absent · 4 runtime-create failed ·
5 slot-create failed (typed code printed; `NOT_LICENSED` without the
licensed package is expected) · 6 submit failed · 7 internal pattern
rejected. (`visibility_check`: 0 match/report · 1 usage · 2 mismatch.)

## What a pass proves (and does not)

- Proves: this exact shim + this backend + this OS show one Xbox Series
  pad with the A pattern to stock processes, and release removes it.
- Does NOT prove: app integration, latency/quality, multi-slot behavior,
  licensing state, or anything about another machine.

## No action on macOS / no remote action

- On macOS this directory is documentation only: run
  `python3 scripts/gamepad/windows_vhid_contract_test.py` (static, stdlib
  only) instead. Never compile or run these `.cpp`/`.bat` files here.
- Never run these binaries against anyone else's Windows host, and never
  commit their outputs: observation logs stay local to the test console.

## Checks performed by the author (no native tooling here)

- New files only under `scripts/gamepad/windows-device-smoke/`; no
  app/core/platform/build/package/Git changes, no SDK download, no driver
  invocation. Author host is macOS: no compiler or device run was
  performed here — Windows MSVC build + device run are the tester's
  explicit local steps above. ABI names/codes mirror
  `lvh_gamepad_abi.h` (`LVH_GP_*` 0..7, `LVH_GP_MAX_SLOTS`,
  `lvh_gp_*` functions) and the lane README burn-in.
