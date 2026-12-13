// GoLive Windows gamepad lane — C ABI implementation over libvirtualhid.
//
// Pinned upstream: LizardByte/libvirtualhid tag v2026.914.1218.10 (MIT
// public SDK headers <libvirtualhid/*.hpp> only). The source-available
// driver/broker/MSI trees and the license service are never included,
// copied, executed, or queried here: this file references no SAL path,
// calls no license API, performs no activation, and loads no DLL by name.
//
// Deployment reality (stated, not claimed): this translation unit compiles
// anywhere the SDK headers parse, but a functional backend exists only on
// native Windows with the already-installed, licensed broker + driver
// package. Creating a Runtime performs no admin action; no admin is
// required or requested by this code. Native Windows + licensed broker is
// still required at runtime and is NOT asserted by this session.
//
// Threading: no locking. One owning thread per runtime; the caller
// serializes submit/close/destroy externally (same contract as the core
// gamepad table: enact synchronously while holding ownership).

#include "lvh_gamepad_abi.h"
#include "lvh_gamepad_map.h"

#include <cstddef>
#include <cstdint>
#include <memory>
#include <new>
#include <utility>
#include <vector>

// Verified upstream declarations used (types.hpp / runtime.hpp /
// profiles.hpp @ v2026.914.1218.10):
//   lvh::Runtime::create(RuntimeOptions) -> std::unique_ptr<Runtime>
//   lvh::Runtime::capabilities() -> const BackendCapabilities&
//     { .supports_gamepad, .requires_installed_driver, ... }
//   lvh::Runtime::create_gamepad(const DeviceProfile&) -> GamepadCreationResult
//     { .status, .gamepad, explicit operator bool }
//   lvh::profiles::xbox_series() -> DeviceProfile
//   lvh::Gamepad::{submit(GamepadState), close(), is_open()}
//   lvh::GamepadState{ buttons/ButtonSet, left/right_stick{x,y},
//                      left/right_trigger, ... } (sensors/battery/contacts
//                      left disengaged: standard fields only)
//   lvh::ButtonSet::set(GamepadButton, bool)
//   lvh::OperationStatus::{ok(), code()} ; lvh::ErrorCode::{...}
// A read-only cross-check of every spelling above lives in the lane README.
#include <libvirtualhid/libvirtualhid.hpp>
#include <libvirtualhid/profiles.hpp>

namespace {

lvh::ErrorCode to_code(lvh::OperationStatus const &status) { return status.code(); }

// Sanitized mapping: backend message strings never cross the ABI.
LvhGpStatus map_status(lvh::OperationStatus const &status) {
  using EC = lvh::ErrorCode;
  switch (to_code(status)) {
    case EC::ok:
      return LVH_GP_OK;
    case EC::invalid_argument:
      return LVH_GP_INVALID_ARG;
    case EC::backend_unavailable:
      return LVH_GP_UNAVAILABLE;
    case EC::device_closed:
      return LVH_GP_CLOSED;
    case EC::unsupported_profile:
      return LVH_GP_UNSUPPORTED;
    case EC::license_required:
    case EC::license_invalid:
    case EC::activation_limit_reached:
    case EC::network_unavailable: // license-provider reachability: a licensing outcome, not I/O
      return LVH_GP_NOT_LICENSED;
    case EC::backend_failure:
      return LVH_GP_BACKEND_FAILURE;
  }
  return LVH_GP_BACKEND_FAILURE;
}

}  // namespace

struct LvhGpRuntime {
  std::unique_ptr<lvh::Runtime> backend;
  std::vector<LvhGpSlot *> slots; // owned; neutral-closed before backend dies
};

struct LvhGpSlot {
  LvhGpRuntime *owner = nullptr; // non-owning; owner destroys slots before backend
  std::unique_ptr<lvh::Gamepad> device; // move-only upstream handle; null until created
  bool open = false;
};

namespace {

LvhGpStatus submit_mapped(LvhGpSlot *slot, LvhGpMapped const &mapped) {
  lvh::GamepadState upstream;
  for (int bit = 0; bit <= 20; ++bit) {
    if ((mapped.button_bits >> (uint32_t)bit) & 1u) {
      upstream.buttons.set(static_cast<lvh::GamepadButton>(bit), true);
    }
  }
  upstream.left_stick.x = mapped.lx;
  upstream.left_stick.y = mapped.ly;
  upstream.right_stick.x = mapped.rx;
  upstream.right_stick.y = mapped.ry;
  upstream.left_trigger = mapped.lt;
  upstream.right_trigger = mapped.rt;
  // Sensors, battery and touch contacts stay disengaged: the core contract
  // carries no such fields, and we submit nothing the host did not own.
  lvh::OperationStatus status;
  try {
    status = slot->device->submit(upstream);
  } catch (...) {
    return LVH_GP_BACKEND_FAILURE;
  }
  if (!status.ok()) return map_status(status);
  return LVH_GP_OK;
}

LvhGpStatus close_slot(LvhGpSlot *slot) {
  // Shutdown order: neutral submit FIRST, then close. Both attempted;
  // the neutral failure (if any) wins so a stuck-open device is visible.
  const LvhGpMapped neutral = lvh_gp_mapped_neutral();
  const LvhGpStatus neutral_status = submit_mapped(slot, neutral);
  lvh::OperationStatus closed;
  try {
    closed = slot->device->close();
  } catch (...) {
    slot->open = false;
    return LVH_GP_BACKEND_FAILURE;
  }
  slot->open = false;
  if (neutral_status != LVH_GP_OK) return neutral_status;
  if (!closed.ok()) return map_status(closed);
  return LVH_GP_OK;
}

}  // namespace

extern "C" {

const char *lvh_gp_status_name(LvhGpStatus status) {
  switch (status) {
    case LVH_GP_OK:
      return "ok";
    case LVH_GP_INVALID_ARG:
      return "invalid_argument";
    case LVH_GP_UNAVAILABLE:
      return "unavailable";
    case LVH_GP_NOT_LICENSED:
      return "not_licensed";
    case LVH_GP_DENIED:
      return "denied";
    case LVH_GP_CLOSED:
      return "closed";
    case LVH_GP_BACKEND_FAILURE:
      return "backend_failure";
    case LVH_GP_UNSUPPORTED:
      return "unsupported";
  }
  return "unknown";
}

LvhGpStatus lvh_gp_probe_available(int *out_available) {
  if (out_available == nullptr) return LVH_GP_INVALID_ARG;
#ifdef _WIN32
  // Presence probe only: construct a runtime, read capabilities, destroy
  // it. No device is created, no profile is requested, and no license API
  // is called (see lvh::license.hpp — deliberately unused). Evidence in
  // this repo's SDK checkout: src/core/*.cpp references no license symbols
  // at all, so Runtime::create performs no activation of its own; native
  // Windows verification is still required before any stronger claim.
  lvh::RuntimeOptions options;
  options.backend = lvh::BackendKind::platform_default;
  std::unique_ptr<lvh::Runtime> runtime;
  try {
    runtime = lvh::Runtime::create(options);
  } catch (...) {
    *out_available = 0;
    return LVH_GP_BACKEND_FAILURE;
  }
  if (!runtime) {
    *out_available = 0;
    return LVH_GP_BACKEND_FAILURE;
  }
  const lvh::BackendCapabilities &caps = runtime->capabilities();
  *out_available = caps.supports_gamepad ? 1 : 0;
  return LVH_GP_OK;
#else
  // This lane deploys on Windows only; elsewhere the honest answer is
  // "not available" without touching anything.
  *out_available = 0;
  return LVH_GP_OK;
#endif
}

LvhGpRuntime *lvh_gp_runtime_create(void) {
#ifdef _WIN32
  lvh::RuntimeOptions options;
  options.backend = lvh::BackendKind::platform_default;
  std::unique_ptr<lvh::Runtime> backend;
  try {
    backend = lvh::Runtime::create(options);
  } catch (...) {
    return nullptr;
  }
  if (!backend) return nullptr;
  // std::nothrow: allocation failure reports null, never throws across C ABI.
  LvhGpRuntime *runtime = new (std::nothrow) LvhGpRuntime();
  if (runtime == nullptr) return nullptr;
  runtime->backend = std::move(backend);
  return runtime;
#else
  return nullptr;
#endif
}

void lvh_gp_runtime_destroy(LvhGpRuntime *runtime) {
  if (runtime == nullptr) return;
  // Owned slots first (each neutral-submitted and closed), then the
  // backend. Slots are removed as they are freed so a failing close cannot
  // strand the rest.
  while (!runtime->slots.empty()) {
    LvhGpSlot *slot = runtime->slots.back();
    runtime->slots.pop_back();
    if (slot->open) {
      (void)close_slot(slot);
    }
    delete slot;
  }
  delete runtime;
}

LvhGpSlot *lvh_gp_slot_create_xbox_series(LvhGpRuntime *runtime, LvhGpStatus *out_status) {
  auto report = [out_status](LvhGpStatus status) -> LvhGpSlot * {
    if (out_status != nullptr) *out_status = status;
    return nullptr;
  };
  if (runtime == nullptr || runtime->backend == nullptr) return report(LVH_GP_INVALID_ARG);
#ifdef _WIN32
  if (runtime->slots.size() >= (std::size_t)LVH_GP_MAX_SLOTS) return report(LVH_GP_DENIED);
  lvh::DeviceProfile profile;
  try {
    // The ONLY profile this ABI can request: standard Xbox Series.
    profile = lvh::profiles::xbox_series();
  } catch (...) {
    return report(LVH_GP_BACKEND_FAILURE);
  }
  lvh::GamepadCreationResult created;
  try {
    created = runtime->backend->create_gamepad(profile);
  } catch (...) {
    return report(LVH_GP_BACKEND_FAILURE);
  }
  if (!created) {
    // Sanitized: the upstream message string is dropped here on purpose.
    return report(map_status(created.status));
  }
  LvhGpSlot *slot = new (std::nothrow) LvhGpSlot();
  if (slot == nullptr) return report(LVH_GP_BACKEND_FAILURE);
  slot->owner = runtime;
  slot->device = std::move(created.gamepad);
  slot->open = true;
  runtime->slots.push_back(slot);
  if (out_status != nullptr) *out_status = LVH_GP_OK;
  return slot;
#else
  (void)runtime;
  return report(LVH_GP_UNSUPPORTED);
#endif
}

LvhGpStatus lvh_gp_slot_submit(LvhGpSlot *slot, const LvhGpInput *input) {
  if (slot == nullptr || input == nullptr) return LVH_GP_INVALID_ARG;
  if (!slot->open) return LVH_GP_CLOSED;
  LvhGpCoreInput core;
  core.buttons = input->buttons;
  core.axes[0] = input->axes[0];
  core.axes[1] = input->axes[1];
  core.axes[2] = input->axes[2];
  core.axes[3] = input->axes[3];
  core.triggers[0] = input->triggers[0];
  core.triggers[1] = input->triggers[1];
  LvhGpMapped mapped;
  if (!lvh_gp_map_core_input(&core, &mapped)) return LVH_GP_INVALID_ARG;
  return submit_mapped(slot, mapped);
}

LvhGpStatus lvh_gp_slot_submit_neutral(LvhGpSlot *slot) {
  if (slot == nullptr) return LVH_GP_INVALID_ARG;
  if (!slot->open) return LVH_GP_CLOSED;
  const LvhGpMapped neutral = lvh_gp_mapped_neutral();
  return submit_mapped(slot, neutral);
}

LvhGpStatus lvh_gp_slot_close(LvhGpSlot *slot) {
  if (slot == nullptr) return LVH_GP_INVALID_ARG;
  if (!slot->open) return LVH_GP_OK; // idempotent
  return close_slot(slot);
}

void lvh_gp_slot_destroy(LvhGpSlot *slot) {
  if (slot == nullptr) return;
  if (slot->open) {
    (void)close_slot(slot);
  }
  if (slot->owner != nullptr) {
    std::vector<LvhGpSlot *> &owned = slot->owner->slots;
    for (std::vector<LvhGpSlot *>::iterator it = owned.begin(); it != owned.end(); ++it) {
      if (*it == slot) {
        owned.erase(it);
        break;
      }
    }
  }
  delete slot;
}

}  // extern "C"
