// GoLive Play Together — stock XInput visibility reader (separate process).
//
// WHAT THIS IS: an independent, official-stock check that the virtual pad
// created by device_smoke.exe is visible to OTHER local processes — the
// actual hardware-evidence claim. It uses only the OS XInput API
// (xinput.h / xinput.lib, part of Windows, no installs) and has ZERO
// project dependencies: no shim headers, no repo includes, no SDK.
//
// WHAT IT CANNOT DO ALONE: XInput cannot tell a virtual pad from a physical
// one. Real-hardware confusion is excluded PROCEDURALLY (see README.md):
// disconnect physical pads when possible, record a BEFORE snapshot with no
// virtual slot, then an AFTER snapshot with exactly one slot holding the
// known A-button pattern, and require the delta to be exactly one pad
// carrying that pattern. If a physical pad is present, stop: identify pads
// manually in joy.cpl instead of trusting counts.
//
// Usage:
//   visibility_check.exe [--expect-count N] [--expect-buttons 0xMASK]
// With no flags it prints a plain report and exits 0. With flags it exits 0
// on match, 2 on mismatch. Masks use XInput wButtons bits; the smoke's
// A-button pattern is 0x1000 (XINPUT_GAMEPAD_A). Neutral is 0x0000 (pad
// present, nothing pressed).

#ifndef _WIN32
#error "visibility_check is Windows-only; macOS runs static checks only (see README.md)"
#endif
#ifndef _M_X64
#error "visibility_check is x64-only"
#endif

#define WIN32_LEAN_AND_MEAN
#include <windows.h>

#include <cstdio>
#include <cstdlib>
#include <cstring>

#include <xinput.h>

static void usage(void) {
  printf("usage:\n");
  printf("  visibility_check.exe [--expect-count N] [--expect-buttons 0xMASK]\n");
  printf("  No flags: report all XInput pads (index, connected, packet,\n");
  printf("  buttons mask, triggers, sticks). Flags: exit 0 on match, 2 on\n");
  printf("  mismatch. A-button pattern mask is 0x1000.\n");
}

int main(int argc, char **argv) {
  int want_count = -1;
  int want_buttons = -1;
  for (int i = 1; i < argc; i++) {
    if (strcmp(argv[i], "--expect-count") == 0) {
      if (i + 1 >= argc) {
        usage();
        return 1;
      }
      want_count = atoi(argv[++i]);
      if (want_count < 0 || want_count > 4) {
        printf("REFUSED reason=expect-count-out-of-range\n");
        return 1;
      }
    } else if (strcmp(argv[i], "--expect-buttons") == 0) {
      if (i + 1 >= argc) {
        usage();
        return 1;
      }
      want_buttons = (int)strtoul(argv[++i], NULL, 0);
      if (want_buttons < 0 || want_buttons > 0xFFFF) {
        printf("REFUSED reason=expect-buttons-out-of-range\n");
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

  int connected = 0;
  int carrying_pattern = 0;
  for (DWORD index = 0; index < XUSER_MAX_COUNT; index++) {
    XINPUT_STATE state;
    memset(&state, 0, sizeof(state));
    DWORD result = XInputGetState(index, &state);
    if (result != ERROR_SUCCESS) {
      printf("PAD index=%u connected=0\n", (unsigned)index);
      continue;
    }
    connected++;
    const XINPUT_GAMEPAD *pad = &state.Gamepad;
    printf("PAD index=%u connected=1 packet=%u buttons=0x%04x "
           "lt=%u rt=%u lx=%d ly=%d rx=%d ry=%d\n",
           (unsigned)index, (unsigned)state.dwPacketNumber,
           (unsigned)pad->wButtons, (unsigned)pad->bLeftTrigger,
           (unsigned)pad->bRightTrigger, (int)pad->sThumbLX,
           (int)pad->sThumbLY, (int)pad->sThumbRX, (int)pad->sThumbRY);
    if (want_buttons >= 0 &&
        (pad->wButtons & (WORD)want_buttons) == (WORD)want_buttons) {
      carrying_pattern++;
    }
  }
  printf("SUMMARY connected=%d\n", connected);
  if (want_buttons >= 0) {
    printf("SUMMARY carrying_pattern=0x%x count=%d\n", (unsigned)want_buttons,
           carrying_pattern);
  }

  if (want_count >= 0 && connected != want_count) {
    printf("MISMATCH reason=connected-count connected=%d expected=%d\n",
           connected, want_count);
    return 2;
  }
  if (want_buttons >= 0 && carrying_pattern != 1) {
    // Exactly one pad must carry the pattern: zero means the virtual pad
    // is not visible; more than one means a physical pad (or second slot)
    // is confounding the run — do not claim success either way.
    printf("MISMATCH reason=pattern-carriers carriers=%d expected=1\n",
           carrying_pattern);
    return 2;
  }
  printf("RESULT=ok\n");
  return 0;
}
