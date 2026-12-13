// GoLive Windows gamepad lane — core -> upstream input mapping (pure).
//
// Maps the normalized core snapshot (core/src/gamepad.rs ControllerState:
// 17 buttons, 4 int16 axes, 2 uint16 triggers) onto the upstream libvirtualhid
// model (lvh::GamepadState: ButtonSet + float sticks/triggers), WITHOUT
// depending on any upstream header. Outputs use upstream bit ordinals and
// float ranges so the shim translates them 1:1.
//
// Verified upstream ordinals (lvh::GamepadButton, types.hpp @ v2026.914.1218.10):
//   a=0 b=1 x=2 y=3 back=4 start=5 guide=6 left_stick=7 right_stick=8
//   left_shoulder=9 right_shoulder=10 dpad_up=11 dpad_down=12 dpad_left=13
//   dpad_right=14 misc1=15 touchpad=16 paddle1..4=17..20
//
// Core button indexes follow the standard 17-button layout:
//   0=A 1=B 2=X 3=Y 4=LB 5=RB 6=LT(digital) 7=RT(digital) 8=Back 9=Start
//   10=LStick 11=RStick 12=DUp 13=DDown 14=DLeft 15=DRight 16=Guide.
//
// Translation rules (all hard bounds; anything outside rejects):
// - Bits 0..16 map by semantic to the upstream ordinals above. Upstream
//   misc1/touchpad/paddles (15..20) have no core counterpart and are never
//   set. Core bits >= 17 reject the snapshot (mirrors core is_valid()).
// - Core LT/RT digital bits (6, 7) have NO upstream ButtonSet counterpart
//   (upstream models triggers analog-only). They are folded into the analog
//   triggers as trigger = analog_norm > 0 ? analog_norm : (bit ? 1.0 : 0.0):
//   a carried analog value is preserved exactly, while a digital-only press
//   still reads as pressed. This is the only value-creating step and it is
//   documented here, not hidden in the shim.
// - Axes: int16 [-32767, 32767] -> float v/32767, clamped to [-1, 1].
//   -32768 has no core meaning and rejects. Order is [lx, ly, rx, ry] with
//   NO axis inversion (no evidence for a flip; see README).
// - Triggers: uint16 [0, 32767] -> float v/32767, clamped to [0, 1].
//   Larger values reject.

#ifndef GOLIVE_LVH_GAMEPAD_MAP_H
#define GOLIVE_LVH_GAMEPAD_MAP_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Upstream button ordinals used by the mapper (verified, see above).
enum LvhGpButtonBit {
  LVH_GP_BIT_A = 0,
  LVH_GP_BIT_B = 1,
  LVH_GP_BIT_X = 2,
  LVH_GP_BIT_Y = 3,
  LVH_GP_BIT_BACK = 4,
  LVH_GP_BIT_START = 5,
  LVH_GP_BIT_GUIDE = 6,
  LVH_GP_BIT_LEFT_STICK = 7,
  LVH_GP_BIT_RIGHT_STICK = 8,
  LVH_GP_BIT_LEFT_SHOULDER = 9,
  LVH_GP_BIT_RIGHT_SHOULDER = 10,
  LVH_GP_BIT_DPAD_UP = 11,
  LVH_GP_BIT_DPAD_DOWN = 12,
  LVH_GP_BIT_DPAD_LEFT = 13,
  LVH_GP_BIT_DPAD_RIGHT = 14
  // misc1/touchpad/paddles (15..20) intentionally absent: no core counterpart.
};

enum {
  LVH_GP_CORE_BUTTONS = 17, // core BUTTON_COUNT
  LVH_GP_CORE_BUTTON_MASK = (1u << 17) - 1u, // bits 0..16
  LVH_GP_CORE_AXIS_LIMIT = 32767,
  LVH_GP_CORE_TRIGGER_LIMIT = 32767
};

// Raw upstream-oriented output (no upstream types involved).
typedef struct LvhGpMapped {
  uint32_t button_bits; // upstream ButtonSet ordinals
  float lx, ly, rx, ry; // [-1, 1]
  float lt, rt; // [0, 1], with LT/RT digital fold applied
} LvhGpMapped;

// Core-shaped input (mirrors core ControllerState layout exactly).
typedef struct LvhGpCoreInput {
  uint32_t buttons;
  int16_t axes[4];
  uint16_t triggers[2];
} LvhGpCoreInput;

static inline float lvh_gp_clampf(float v, float lo, float hi) {
  if (v < lo) return lo;
  if (v > hi) return hi;
  return v;
}

// Translate one snapshot. Returns 1 and fills *out on success; returns 0 and
// leaves *out zeroed when the input is outside the core contract (stray
// button bits, axis -32768, trigger > 32767). Null pointers return 0.
static inline int lvh_gp_map_core_input(const LvhGpCoreInput *in, LvhGpMapped *out) {
  // Core-index -> upstream-ordinal table (-1 = trigger fold, no button).
  static const int kButtonToBit[17] = {
      0,  // 0 A -> a
      1,  // 1 B -> b
      2,  // 2 X -> x
      3,  // 3 Y -> y
      9,  // 4 LB -> left_shoulder
      10, // 5 RB -> right_shoulder
      -1, // 6 LT digital -> trigger fold
      -1, // 7 RT digital -> trigger fold
      4,  // 8 Back -> back
      5,  // 9 Start -> start
      7,  // 10 LStick -> left_stick
      8,  // 11 RStick -> right_stick
      11, // 12 DUp -> dpad_up
      12, // 13 DDown -> dpad_down
      13, // 14 DLeft -> dpad_left
      14, // 15 DRight -> dpad_right
      6   // 16 Guide -> guide
  };
  LvhGpMapped zero = {0u, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f};
  if (out == 0) return 0;
  *out = zero;
  if (in == 0) return 0;
  if ((in->buttons & ~((uint32_t)LVH_GP_CORE_BUTTON_MASK)) != 0) return 0;
  for (int i = 0; i < 4; ++i) {
    if (in->axes[i] < -LVH_GP_CORE_AXIS_LIMIT || in->axes[i] > LVH_GP_CORE_AXIS_LIMIT) return 0;
  }
  if (in->triggers[0] > (uint16_t)LVH_GP_CORE_TRIGGER_LIMIT) return 0;
  if (in->triggers[1] > (uint16_t)LVH_GP_CORE_TRIGGER_LIMIT) return 0;
  for (int i = 0; i < 17; ++i) {
    if ((in->buttons >> i) & 1u) {
      const int bit = kButtonToBit[i];
      if (bit >= 0) out->button_bits |= (uint32_t)1u << (uint32_t)bit;
    }
  }
  out->lx = lvh_gp_clampf((float)in->axes[0] / 32767.0f, -1.0f, 1.0f);
  out->ly = lvh_gp_clampf((float)in->axes[1] / 32767.0f, -1.0f, 1.0f);
  out->rx = lvh_gp_clampf((float)in->axes[2] / 32767.0f, -1.0f, 1.0f);
  out->ry = lvh_gp_clampf((float)in->axes[3] / 32767.0f, -1.0f, 1.0f);
  {
    const float lt_norm = lvh_gp_clampf((float)in->triggers[0] / 32767.0f, 0.0f, 1.0f);
    const float rt_norm = lvh_gp_clampf((float)in->triggers[1] / 32767.0f, 0.0f, 1.0f);
    const float lt_bit = ((in->buttons >> 6) & 1u) ? 1.0f : 0.0f;
    const float rt_bit = ((in->buttons >> 7) & 1u) ? 1.0f : 0.0f;
    out->lt = lt_norm > 0.0f ? lt_norm : lt_bit;
    out->rt = rt_norm > 0.0f ? rt_norm : rt_bit;
  }
  return 1;
}

// Neutral (all-released, centered) mapped output: what shutdown submits.
static inline LvhGpMapped lvh_gp_mapped_neutral(void) {
  LvhGpMapped out = {0u, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f};
  return out;
}

#ifdef __cplusplus
} // extern "C"
#endif

#endif // GOLIVE_LVH_GAMEPAD_MAP_H
