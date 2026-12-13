// GoLive Play Together — Windows-local LVH device smoke (explicit consent only).
//
// WHAT THIS IS: the smallest runnable harness that makes one standard Xbox
// Series virtual gamepad visible to other local processes through the
// already-reviewed project shim (`platform-windows/src/gamepad_lvh/`), so a
// human on a real Windows host can prove device visibility with stock OS
// tools. It is NOT part of the app, NOT linked by any crate, and NEVER runs
// anywhere except a local Windows/x64 MSVC console owned by the tester.
//
// WHAT IT NEVER DOES (hard rules, enforced by construction):
// - Default run is PROBE ONLY: no device is created, no profile requested.
// - Device creation requires TWO explicit local acts on the same command
//   line: the `--create-xbox-series` flag AND the environment variable
//   `GOLIVE_LVH_SMOKE_CREATE=YES`. Anything else refuses with exit code 1
//   and creates nothing.
// - Exactly ONE slot, exactly the Xbox Series profile, exactly the shim ABI.
//   No keyboard/mouse/touch/pen paths exist in this file.
// - No license reads, validation, activation, keys, or plan checks; no
//   broker/driver/MSI contact; no installs; no LoadLibrary/guessed paths;
//   no admin required. The licensed broker + driver package is a separate
//   prerequisite the tester installs themselves; this file never bundles,
//   activates, or asserts it beyond reporting the shim's typed code.
// - No synthetic OS input (no SendInput/keybd_event): the only input path
//   is the shim's submit of a known neutral/A-button pattern.
// - Backend message strings never cross the ABI: only `lvh_gp_status_name()`
//   fixed labels (static storage) plus numeric codes are printed.
//
// BUILD: see build.bat in this directory (explicit include/lib args only).
// RUN: see README.md in this directory. Default `device_smoke.exe` with no
// args is the safe probe. `visibility_check.exe` (stock XInput reader, no
// project deps) and joy.cpl prove other-process visibility.

#ifndef _WIN32
#error "windows-device-smoke is Windows-only; macOS runs static checks only (see README.md)"
#endif
#ifndef _M_X64
#error "windows-device-smoke is x64-only"
#endif

#define WIN32_LEAN_AND_MEAN
#include <windows.h>

#include <cstdio>
#include <cstdlib>
#include <cstring>

#include "lvh_gamepad_abi.h"

// Known test patterns. Layout mirrors the ABI contract exactly:
// bit 0 = button A; axes centered; triggers released.
static LvhGpInput test_pattern_neutral(void) {
  LvhGpInput input;
  input.buttons = 0;
  input.axes[0] = 0;
  input.axes[1] = 0;
  input.axes[2] = 0;
  input.axes[3] = 0;
  input.triggers[0] = 0;
  input.triggers[1] = 0;
  return input;
}

static LvhGpInput test_pattern_a_button(void) {
  LvhGpInput input = test_pattern_neutral();
  input.buttons = 1u << 0;  // A only; every other bit released.
  return input;
}

// Local mirror of the ABI bounds (defense in depth; the shim re-validates).
static int pattern_valid(const LvhGpInput *input) {
  if (input == NULL) return 0;
  if (input->buttons >= (1u << 17)) return 0;
  for (int i = 0; i < 4; i++) {
    if (input->axes[i] < -32767 || input->axes[i] > 32767) return 0;
  }
  if (input->triggers[0] > 32767 || input->triggers[1] > 32767) return 0;
  return 1;
}

static void print_status(const char *what, LvhGpStatus status) {
  // Fixed labels only; never a backend string.
  printf("%s status=%s code=%d\n", what, lvh_gp_status_name(status),
         (int)status);
}

// RAII guards: release is prompt and ordered (neutral, close, destroy)
// on every path, including failures after creation.
typedef struct SmokeGuard {
  LvhGpRuntime *runtime;
  LvhGpSlot *slot;
} SmokeGuard;

static void guard_init(SmokeGuard *guard) {
  guard->runtime = NULL;
  guard->slot = NULL;
}

static void guard_release(SmokeGuard *guard) {
  if (guard->slot != NULL) {
    // Close neutral-submits before close (shim-side) and is idempotent.
    LvhGpStatus closed = lvh_gp_slot_close(guard->slot);
    printf("CLOSE status=%s code=%d\n", lvh_gp_status_name(closed),
           (int)closed);
    lvh_gp_slot_destroy(guard->slot);
    guard->slot = NULL;
  }
  if (guard->runtime != NULL) {
    lvh_gp_runtime_destroy(guard->runtime);
    guard->runtime = NULL;
  }
}

static void usage(void) {
  printf("usage:\n");
  printf("  device_smoke.exe\n");
  printf("    Probe only. No device is created. Exit 0 = backend present,\n");
  printf("    exit 3 = probe completed, backend absent.\n");
  printf("  device_smoke.exe --create-xbox-series [--hold-seconds N]\n");
  printf("    Creates ONE Xbox Series slot ONLY when the environment also\n");
  printf("    holds GOLIVE_LVH_SMOKE_CREATE=YES (explicit local consent).\n");
  printf("    Submits neutral, then A-button, holds N seconds (1..60,\n");
  printf("    default 5) for independent observation, then neutral-submit,\n");
  printf("    close, destroy. Exit 0 = full cycle completed.\n");
}

int main(int argc, char **argv) {
  int want_create = 0;
  int hold_seconds = 5;
  for (int i = 1; i < argc; i++) {
    if (strcmp(argv[i], "--create-xbox-series") == 0) {
      want_create = 1;
    } else if (strcmp(argv[i], "--hold-seconds") == 0) {
      if (i + 1 >= argc) {
        usage();
        return 1;
      }
      hold_seconds = atoi(argv[++i]);
      if (hold_seconds < 1 || hold_seconds > 60) {
        printf("REFUSED reason=hold-seconds-out-of-range\n");
        return 1;
      }
    } else if (strcmp(argv[i], "-h") == 0 ||
               strcmp(argv[i], "--help") == 0) {
      usage();
      return 0;
    } else {
      usage();
      return 1;
    }
  }

  // Step 1 (always): presence probe. No device, no profile, no license API.
  int available = 0;
  LvhGpStatus probed = lvh_gp_probe_available(&available);
  print_status("PROBE", probed);
  printf("PROBE available=%d\n", available);
  if (probed != LVH_GP_OK) {
    printf("RESULT=probe-failed (no device created)\n");
    return 2;
  }
  if (want_create == 0) {
    printf("RESULT=probe-only (no device created)\n");
    return available ? 0 : 3;
  }

  // Step 2: dual local consent for the device-creating path.
  const char *consent = getenv("GOLIVE_LVH_SMOKE_CREATE");
  if (consent == NULL || strcmp(consent, "YES") != 0) {
    printf("REFUSED reason=create-requires-env-GOLIVE_LVH_SMOKE_CREATE=YES\n");
    printf("RESULT=no-device-created\n");
    return 1;
  }
  if (!available) {
    printf("REFUSED reason=probe-reports-no-backend\n");
    printf("RESULT=no-device-created\n");
    return 3;
  }

  // Step 3: explicit creation of exactly one Xbox Series slot.
  SmokeGuard guard;
  guard_init(&guard);
  guard.runtime = lvh_gp_runtime_create();
  if (guard.runtime == NULL) {
    printf("RUNTIME status=unavailable code=2\n");
    printf("RESULT=runtime-create-failed (no device created)\n");
    return 4;
  }
  printf("RUNTIME status=ok code=0\n");

  LvhGpStatus create_status = LVH_GP_BACKEND_FAILURE;
  guard.slot = lvh_gp_slot_create_xbox_series(guard.runtime, &create_status);
  print_status("CREATE", create_status);
  if (guard.slot == NULL) {
    // Typed code only (NOT_LICENSED without the licensed broker package,
    // UNAVAILABLE without the driver, DENIED when full). No device exists.
    printf("RESULT=slot-create-failed (no device created)\n");
    guard_release(&guard);
    return 5;
  }
  printf("CREATE profile=xbox-series slots=1\n");

  LvhGpInput neutral = test_pattern_neutral();
  LvhGpInput press_a = test_pattern_a_button();
  if (!pattern_valid(&neutral) || !pattern_valid(&press_a)) {
    printf("REFUSED reason=internal-pattern-out-of-contract\n");
    guard_release(&guard);
    return 7;
  }
  LvhGpStatus submitted = lvh_gp_slot_submit(guard.slot, &neutral);
  print_status("SUBMIT-NEUTRAL", submitted);
  if (submitted != LVH_GP_OK) {
    printf("RESULT=submit-failed\n");
    guard_release(&guard);
    return 6;
  }
  submitted = lvh_gp_slot_submit(guard.slot, &press_a);
  print_status("SUBMIT-A-BUTTON", submitted);
  if (submitted != LVH_GP_OK) {
    printf("RESULT=submit-failed\n");
    guard_release(&guard);
    return 6;
  }
  printf("DEVICE-VISIBLE buttons=0x1 hold_seconds=%d\n", hold_seconds);
  printf("CHECK-NOW run visibility_check.exe or joy.cpl in another window;\n");
  printf("CHECK-NOW expect exactly one pad carrying A-button, then release.\n");
  Sleep((DWORD)(hold_seconds * 1000));

  submitted = lvh_gp_slot_submit_neutral(guard.slot);
  print_status("SUBMIT-NEUTRAL-AFTER", submitted);
  guard_release(&guard);
  printf("RESULT=released (neutral submitted, slot closed, runtime destroyed)\n");
  printf("VERIFY-GONE re-run visibility_check.exe: the pad must be absent.\n");
  return (submitted == LVH_GP_OK) ? 0 : 6;
}
