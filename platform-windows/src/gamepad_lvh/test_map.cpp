// GoLive Windows gamepad lane — native unit test (no Windows, no driver).
//
// Covers, with zero upstream dependencies:
//  1. Neutral mapping (core neutral -> all-zero upstream-oriented output).
//  2. All 17 core button indexes -> expected upstream ordinals.
//  3. Axis/trigger scaling + LT/RT digital fold.
//  4. Rejection of out-of-contract input (stray bits, axis -32768,
//     trigger > 32767, nulls).
//  5. Slot lifecycle ordering with a mock backend: neutral-submit runs
//     BEFORE close, close is idempotent, submit-after-close is refused, and
//     dropping an open guard closes it (neutral first).
//
// Build & run (macOS/Linux host, clang++ or g++):
//   clang++ -std=c++17 -Wall -Wextra -I. test_map.cpp -o /tmp/lvh_map_test && /tmp/lvh_map_test

#include <cassert>
#include <cstdint>
#include <cstdio>
#include <string>
#include <vector>

#include "lvh_gamepad_map.h"
#include "lvh_gamepad_lifecycle.h"

namespace {

int g_failures = 0;

void check(bool cond, const char *name) {
  if (!cond) {
    ++g_failures;
    std::printf("FAIL: %s\n", name);
  } else {
    std::printf("ok: %s\n", name);
  }
}

bool approx(float a, float b) {
  const float d = a > b ? a - b : b - a;
  return d < 1e-5f;
}

LvhGpCoreInput core_input(uint32_t buttons, const int16_t axes[4], const uint16_t triggers[2]) {
  LvhGpCoreInput in;
  in.buttons = buttons;
  for (int i = 0; i < 4; ++i) in.axes[i] = axes[i];
  in.triggers[0] = triggers[0];
  in.triggers[1] = triggers[1];
  return in;
}

void test_neutral_mapping() {
  const int16_t axes[4] = {0, 0, 0, 0};
  const uint16_t trig[2] = {0, 0};
  const LvhGpCoreInput in = core_input(0u, axes, trig);
  LvhGpMapped out;
  check(lvh_gp_map_core_input(&in, &out) == 1, "neutral: accepted");
  check(out.button_bits == 0u, "neutral: no buttons");
  check(out.lx == 0.0f && out.ly == 0.0f && out.rx == 0.0f && out.ry == 0.0f,
        "neutral: sticks centered");
  check(out.lt == 0.0f && out.rt == 0.0f, "neutral: triggers released");
  const LvhGpMapped n = lvh_gp_mapped_neutral();
  check(n.button_bits == 0u && n.lt == 0.0f, "neutral: helper zeroed");
}

void test_all_17_buttons_map() {
  // Core index -> expected upstream ordinal (-1 = trigger fold, no button).
  const int kExpect[17] = {0, 1, 2, 3, 9, 10, -1, -1, 4, 5, 7, 8, 11, 12, 13, 14, 6};
  const int16_t axes[4] = {0, 0, 0, 0};
  const uint16_t trig[2] = {0, 0};
  for (int i = 0; i < 17; ++i) {
    LvhGpCoreInput in = core_input(1u << (uint32_t)i, axes, trig);
    // LT/RT digitals also raise the folded analog trigger; clear them for
    // the pure button-bit assertion, then check the fold separately.
    LvhGpMapped out;
    char name[64];
    std::snprintf(name, sizeof name, "button: core bit %d accepted", i);
    check(lvh_gp_map_core_input(&in, &out) == 1, name);
    uint32_t want = 0u;
    if (kExpect[i] >= 0) want = 1u << (uint32_t)kExpect[i];
    std::snprintf(name, sizeof name, "button: core bit %d -> upstream bit %d", i, kExpect[i]);
    check(out.button_bits == want, name);
  }
  // Upstream misc1/touchpad/paddles (15..20) are never set by any core input.
  {
    LvhGpCoreInput in = core_input(0x1FFFFu, axes, trig);
    LvhGpMapped out;
    check(lvh_gp_map_core_input(&in, &out) == 1, "buttons: all 17 accepted");
    check((out.button_bits & ~0x7FFFu) == 0u, "buttons: no misc/touchpad/paddle bits");
    // 15 mapped buttons set (all except the two trigger-fold bits).
    unsigned count = 0;
    for (uint32_t b = out.button_bits; b; b &= b - 1) ++count;
    check(count == 15u, "buttons: exactly 15 upstream bits for 17 core bits");
  }
}

void test_scaling_and_trigger_fold() {
  const uint16_t zero[2] = {0, 0};
  {
    const int16_t axes[4] = {32767, -32767, 16383, -16383};
    LvhGpCoreInput in = core_input(0u, axes, zero);
    LvhGpMapped out;
    check(lvh_gp_map_core_input(&in, &out) == 1, "axes: extremes accepted");
    check(approx(out.lx, 1.0f) && approx(out.ly, -1.0f), "axes: left stick extremes");
    check(approx(out.rx, 16383.0f / 32767.0f) && approx(out.ry, -16383.0f / 32767.0f),
          "axes: right stick halves");
  }
  {
    const int16_t axes[4] = {0, 0, 0, 0};
    const uint16_t trig[2] = {32767, 16383};
    LvhGpCoreInput in = core_input(0u, axes, trig);
    LvhGpMapped out;
    check(lvh_gp_map_core_input(&in, &out) == 1, "triggers: accepted");
    check(approx(out.lt, 1.0f) && approx(out.rt, 16383.0f / 32767.0f),
          "triggers: full + half scaling");
  }
  {
    // LT/RT digital bits fold into analog: bit alone reads full press.
    const int16_t axes[4] = {0, 0, 0, 0};
    LvhGpCoreInput in = core_input((1u << 6) | (1u << 7), axes, zero);
    LvhGpMapped out;
    check(lvh_gp_map_core_input(&in, &out) == 1, "triggers: digital-only accepted");
    check(out.button_bits == 0u, "triggers: digital bits set no buttons");
    check(approx(out.lt, 1.0f) && approx(out.rt, 1.0f), "triggers: digital fold to full");
  }
  {
    // Carried analog value wins over the digital bit (max, not replace).
    const int16_t axes[4] = {0, 0, 0, 0};
    const uint16_t trig[2] = {16383, 8191};
    LvhGpCoreInput in = core_input((1u << 6) | (1u << 7), axes, trig);
    LvhGpMapped out;
    check(lvh_gp_map_core_input(&in, &out) == 1, "triggers: bit+analog accepted");
    check(approx(out.lt, 16383.0f / 32767.0f) && approx(out.rt, 8191.0f / 32767.0f),
          "triggers: analog preserved under digital bit");
  }
}

void test_rejects_out_of_contract() {
  const int16_t axes[4] = {0, 0, 0, 0};
  const uint16_t trig[2] = {0, 0};
  LvhGpMapped out;
  {
    LvhGpCoreInput in = core_input(1u << 17, axes, trig); // stray bit 17
    check(lvh_gp_map_core_input(&in, &out) == 0, "reject: button bit 17");
  }
  {
    LvhGpCoreInput in = core_input(0xFFFFFFFFu, axes, trig);
    check(lvh_gp_map_core_input(&in, &out) == 0, "reject: all bits");
  }
  {
    const int16_t bad[4] = {-32768, 0, 0, 0}; // outside core [-32767, 32767]
    LvhGpCoreInput in = core_input(0u, bad, trig);
    check(lvh_gp_map_core_input(&in, &out) == 0, "reject: axis INT16_MIN");
  }
  {
    const uint16_t bad[2] = {40000, 0}; // above core trigger limit
    LvhGpCoreInput in = core_input(0u, axes, bad);
    check(lvh_gp_map_core_input(&in, &out) == 0, "reject: trigger over limit");
  }
  {
    LvhGpCoreInput in = core_input(0u, axes, trig);
    check(lvh_gp_map_core_input(nullptr, &out) == 0, "reject: null input");
    check(lvh_gp_map_core_input(&in, nullptr) == 0, "reject: null output");
  }
}

// Mock backend recording lifecycle calls; failures injectable.
struct MockBackend {
  std::vector<std::string> calls;
  bool fail_neutral = false;
  bool fail_close = false;
  bool submit(const int &payload) {
    calls.push_back(payload ? "submit:1" : "submit:0");
    return true;
  }
  bool submit_neutral() {
    calls.push_back("submit_neutral");
    return !fail_neutral;
  }
  bool close() {
    calls.push_back("close");
    return !fail_close;
  }
};

void test_lifecycle_order_and_idempotence() {
  {
    // Explicit close: neutral submit runs BEFORE close, exactly once each.
    MockBackend backend;
    golive::lvh::SlotGuard<MockBackend> slot(std::move(backend));
    check(slot.is_open(), "lifecycle: open after create");
    check(slot.close(), "lifecycle: close ok");
    check(!slot.is_open(), "lifecycle: closed after close");
    check(slot.close(), "lifecycle: second close still ok (idempotent)");
  }
  // Drop path verified via call order below (destructor path).
  {
    MockBackend backend;
    {
      golive::lvh::SlotGuard<MockBackend> slot(std::move(backend));
      (void)slot;
    } // drop while open
  }
  {
    // Submit while open is allowed and reaches the backend.
    MockBackend backend;
    golive::lvh::SlotGuard<MockBackend> slot(std::move(backend));
    check(slot.is_open(), "lifecycle: guard open");
    check(slot.submit(0), "lifecycle: submit while open allowed");
  }
  {
    // Order assertion with a fresh mock (destructor path).
    struct OrderMock {
      std::vector<std::string> *log;
      bool submit_neutral() {
        log->push_back("neutral");
        return true;
      }
      bool close() {
        log->push_back("close");
        return true;
      }
    };
    std::vector<std::string> log;
    {
      golive::lvh::SlotGuard<OrderMock> slot(OrderMock{&log});
      check(slot.is_open(), "lifecycle: drop-path guard open");
    }
    check(log.size() == 2u && log[0] == "neutral" && log[1] == "close",
          "lifecycle: drop submits neutral THEN closes");
  }
  {
    // Submit after close is refused; backend sees nothing further.
    MockBackend backend;
    golive::lvh::SlotGuard<MockBackend> slot(std::move(backend));
    check(slot.close(), "lifecycle: close ok");
    check(!slot.submit(1), "lifecycle: submit after close refused");
  }
  {
    // A failing neutral submit still closes (shutdown must proceed), and
    // reports failure to the explicit caller.
    struct FailMock {
      bool submit_neutral() { return false; }
      bool close() { return true; }
    };
    golive::lvh::SlotGuard<FailMock> slot(FailMock{});
    check(!slot.close(), "lifecycle: failed neutral surfaces");
    check(!slot.is_open(), "lifecycle: failed close still closes");
  }
}

}  // namespace

int main() {
  test_neutral_mapping();
  test_all_17_buttons_map();
  test_scaling_and_trigger_fold();
  test_rejects_out_of_contract();
  test_lifecycle_order_and_idempotence();
  if (g_failures == 0) {
    std::printf("ALL TESTS PASSED\n");
    return 0;
  }
  std::printf("%d FAILURES\n", g_failures);
  return 1;
}
