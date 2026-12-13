// GoLive Windows gamepad lane — backend-agnostic slot lifecycle (header-only).
//
// Encodes the one rule the lane never breaks: shutdown submits neutral
// BEFORE close, close is idempotent, and nothing is submitted after close.
// The logic is generic over a Backend policy so the exact same transitions
// are unit-tested with a mock (see test_map.cpp) and reused by the real
// upstream backend in lvh_gamepad_shim.cpp.
//
// Backend policy requirements (duck-typed):
//   bool submit_neutral(); // submit the neutral state; false on failure
//   bool close();          // close the device; idempotent, false on failure

#ifndef GOLIVE_LVH_GAMEPAD_LIFECYCLE_H
#define GOLIVE_LVH_GAMEPAD_LIFECYCLE_H

namespace golive {
namespace lvh {

// Ordered lifecycle events, for tests and diagnostics (no payloads).
enum class SlotEvent {
  kSubmitNeutral,
  kClose,
};

template <typename Backend>
class SlotGuard {
 public:
  explicit SlotGuard(Backend backend) : backend_(backend), open_(true) {}

  SlotGuard(const SlotGuard &) = delete;
  SlotGuard &operator=(const SlotGuard &) = delete;
  SlotGuard(SlotGuard &&other) noexcept
      : backend_(other.backend_), open_(other.open_) {
    other.open_ = false;
  }
  SlotGuard &operator=(SlotGuard &&) = delete;

  // Destructor closes an open slot: neutral-submit first, then close.
  // Failures are swallowed by design (destructors must not throw, and a
  // dead backend needs no second opinion); explicit close() reports them.
  ~SlotGuard() {
    if (open_) {
      backend_.submit_neutral();
      backend_.close();
    }
  }

  // Neutral-submit then close. Idempotent: closing an already-closed slot
  // succeeds without touching the backend. Returns false only when the
  // backend itself reports failure.
  bool close() {
    if (!open_) return true;
    const bool submitted = backend_.submit_neutral();
    const bool closed = backend_.close();
    open_ = false;
    return submitted && closed;
  }

  // Submit a mapped payload through the backend. Rejected after close.
  template <typename Payload>
  bool submit(const Payload &payload) {
    if (!open_) return false;
    return backend_.submit(payload);
  }

  bool is_open() const { return open_; }

 private:
  Backend backend_;
  bool open_;
};

}  // namespace lvh
}  // namespace golive

#endif  // GOLIVE_LVH_GAMEPAD_LIFECYCLE_H
