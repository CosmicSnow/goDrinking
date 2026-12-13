// GoLive Windows gamepad lane — C ABI for the libvirtualhid (LVH) shim.
//
// SCOPE (read before wiring): this header is OS-neutral C. It declares an
// explicit, user-action-gated lifecycle for exactly one kind of virtual
// device — a standard Xbox Series gamepad — backed at runtime (Windows only)
// by the already-installed, licensed LizardByte broker + driver. It never
// loads DLLs by guessed install names, never touches licensing (no keys,
// no reads, no validation calls), and never requires admin.
//
// Pinned upstream: LizardByte/libvirtualhid tag v2026.914.1218.10.
// Only MIT-licensed public SDK headers are referenced
// (<libvirtualhid/*.hpp>); the source-available driver/broker/MSI trees are
// never included, copied, or executed by this lane (see README.md).
//
// Threading: the shim performs no locking. One owning thread per runtime;
// submit/close/destroy must be externally serialized by the caller.

#ifndef GOLIVE_LVH_GAMEPAD_ABI_H
#define GOLIVE_LVH_GAMEPAD_ABI_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Opaque RAII owners (defined in lvh_gamepad_shim.cpp). A runtime owns its
// backend state; each slot owns one virtual gamepad lifetime. Handles are
// never null when returned successfully; passing null anywhere is
// LVH_GP_INVALID_ARG.
typedef struct LvhGpRuntime LvhGpRuntime;
typedef struct LvhGpSlot LvhGpSlot;

// Sanitized, typed status. Backend message strings NEVER cross this ABI
// (they can carry host paths); use lvh_gp_status_name() for fixed labels.
typedef enum LvhGpStatus {
  LVH_GP_OK = 0,
  LVH_GP_INVALID_ARG = 1, // null handle, bad input, or rejected out-of-range state
  LVH_GP_UNAVAILABLE = 2, // no functional gamepad backend on this host
  LVH_GP_NOT_LICENSED = 3, // backend requires an active machine license (we never activate)
  LVH_GP_DENIED = 4, // policy refusal: no owning user action, or slot table full
  LVH_GP_CLOSED = 5, // operation on a closed slot
  LVH_GP_BACKEND_FAILURE = 6, // backend failed the operation
  LVH_GP_UNSUPPORTED = 7 // wrong OS / profile or backend cannot do this
} LvhGpStatus;

// Fixed status label (static storage, never a backend string).
const char *lvh_gp_status_name(LvhGpStatus status);

// Maximum simultaneously owned gamepad slots per runtime. Mirrors the core
// controller table (core/src/gamepad.rs MAX_CONTROLLERS); each slot is still
// created explicitly, one Xbox Series device at a time.
enum { LVH_GP_MAX_SLOTS = 4 };

// Normalized input snapshot. Layout mirrors core ControllerState exactly:
//   buttons: bit i (0..16) = standard button i pressed; bits >= 17 reject.
//   axes: [lx, ly, rx, ry] in [-32767, 32767]; -32768 rejects.
//   triggers: [lt, rt] in [0, 32767]; larger values reject.
// See lvh_gamepad_map.h for the exact upstream translation (core button
// indexes 6/7 are LT/RT digitals folded into the analog triggers; upstream
// has no digital counterpart for them).
typedef struct LvhGpInput {
  uint32_t buttons;
  int16_t axes[4];
  uint16_t triggers[2];
} LvhGpInput;

// Local availability probe. Creates NO device, calls NO license API, and
// performs NO activation: it constructs a runtime, reads backend
// capabilities, and destroys it. Sets *out_available to 1 when a functional
// gamepad backend is present, 0 otherwise. This is NOT proof of a licensed
// broker or an installed driver package — creation still requires those at
// runtime on native Windows. Returns LVH_GP_OK on a completed probe,
// LVH_GP_INVALID_ARG when out_available is null.
LvhGpStatus lvh_gp_probe_available(int *out_available);

// Create the shim runtime (platform-default backend; no backend selection
// is exposed). Returns null on failure. Must be called on the owning user
// action only — the runtime performs no input by itself, but its slots can.
// The caller owns the result and must call lvh_gp_runtime_destroy.
LvhGpRuntime *lvh_gp_runtime_create(void);

// Destroy the runtime. Any still-open owned slots are neutral-submitted and
// closed first (submit-neutral-before-close ordering), then freed. Null-safe.
void lvh_gp_runtime_destroy(LvhGpRuntime *runtime);

// Create exactly one standard Xbox Series gamepad slot on an explicit owning
// user action. No other profile is reachable through this ABI. Returns null
// on failure (with *out_status set when out_status is non-null): backend
// missing -> UNAVAILABLE, broker demanding a license -> NOT_LICENSED,
// slot table full -> DENIED.
LvhGpSlot *lvh_gp_slot_create_xbox_series(LvhGpRuntime *runtime,
                                          LvhGpStatus *out_status);

// Submit one validated input snapshot. Rejects (INVALID_ARG) any state the
// core contract rejects; values are translated per lvh_gamepad_map.h.
LvhGpStatus lvh_gp_slot_submit(LvhGpSlot *slot, const LvhGpInput *input);

// Submit the neutral (all-released, centered) state. Safe to call any time
// the slot is open; required before close.
LvhGpStatus lvh_gp_slot_submit_neutral(LvhGpSlot *slot);

// Neutral-submit then close. Idempotent: closing an already-closed slot
// returns LVH_GP_OK. After close, submit returns LVH_GP_CLOSED.
LvhGpStatus lvh_gp_slot_close(LvhGpSlot *slot);

// Close-if-open (neutral-submit then close), then free the slot. Null-safe.
void lvh_gp_slot_destroy(LvhGpSlot *slot);

#ifdef __cplusplus
} // extern "C"
#endif

#endif // GOLIVE_LVH_GAMEPAD_ABI_H
