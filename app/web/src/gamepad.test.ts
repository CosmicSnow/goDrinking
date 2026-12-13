import { describe, expect, it } from "vitest";
import { normalizeGamepad, startGamepadCapture, type GamepadCaptureScheduler, type GamepadWireState } from "./gamepad";

function pad(overrides: Partial<Gamepad> = {}): Gamepad {
  const buttons = Array.from({ length: 17 }, (_, i) => ({
    pressed: i === 0,
    touched: false,
    value: i === 6 ? 0.25 : i === 7 ? 1 : 0,
  }));
  return {
    id: "controller-A",
    index: 0,
    connected: true,
    mapping: "standard",
    axes: [-1, 0.5, 2, -2],
    buttons,
    timestamp: 0,
    vibrationActuator: null,
    hapticActuators: [],
    ...overrides,
  } as unknown as Gamepad;
}

class Clock implements GamepadCaptureScheduler {
  callback: (() => void) | null = null;
  delay = 0;
  setInterval(callback: () => void, delay: number) {
    this.callback = callback;
    this.delay = delay;
    return callback;
  }
  clearInterval() { this.callback = null; }
  tick() { this.callback?.(); }
}

describe("viewer gamepad normalization and capture", () => {
  it("normalizes standard mapping, clamps unusual finite ranges, and rejects invalid values", () => {
    const state = normalizeGamepad(pad());
    expect(state).toEqual({
      buttons: 129,
      axes: [-32767, 16384, 32767, -32767],
      triggers: [8192, 32767],
    });
    expect(normalizeGamepad(pad({ mapping: "" }))).toBeNull();
    expect(normalizeGamepad(pad({ axes: [Number.NaN, 0, 0, 0] }))).toBeNull();
    expect(normalizeGamepad(pad({ buttons: [] }))).toBeNull();
  });

  it("neutralizes after an in-flight write on unplug without replaying queued input", async () => {
    const clock = new Clock();
    let device: Gamepad | null = pad();
    const writes: number[] = [];
    let release!: () => void;
    const pending = new Promise<void>((done) => { release = done; });
    startGamepadCapture({
      index: 0, verifiedLease: () => "grant", getGamepads: () => [device],
      visible: () => true, focused: () => true, scheduler: clock, neutralOnStop: true,
      send: async (s) => { writes.push(s.buttons); await pending; },
    });
    clock.tick();
    clock.tick();
    device = null;
    clock.tick();
    expect(writes).toHaveLength(1);
    release();
    await Promise.resolve();
    await Promise.resolve();
    expect(writes).toEqual([normalizeGamepad(pad())!.buttons, 0]);
  });

  it("gates capture, bounds sends, coalesces bursts, and stops closed on lease/focus/device changes", async () => {
    const clock = new Clock();
    let device: Gamepad | null = pad();
    let lease: string | null = null;
    let focused = true;
    let release!: () => void;
    const firstSend = new Promise<void>((resolve) => { release = resolve; });
    const writes: Array<{ state: GamepadWireState; lease: string }> = [];
    let deferFirst = true;
    const options = {
      index: 0,
      verifiedLease: () => lease,
      send: async (state: GamepadWireState, sentLease: string) => {
        writes.push({ state, lease: sentLease });
        if (deferFirst) {
          deferFirst = false;
          await firstSend;
        }
      },
      getGamepads: () => [device],
      visible: () => true,
      focused: () => focused,
      scheduler: clock,
    };
    expect(startGamepadCapture(options)).toBeNull();
    lease = "verified-1";
    const capture = startGamepadCapture(options)!;
    expect(clock.delay).toBeGreaterThanOrEqual(17);
    expect(clock.delay).toBeLessThanOrEqual(33);
    clock.tick();
    clock.tick();
    clock.tick();
    expect(writes).toHaveLength(1);
    release();
    await Promise.resolve();
    await Promise.resolve();
    expect(writes).toHaveLength(2); // only newest full state was retained

    lease = "verified-2";
    clock.tick();
    expect(clock.callback).toBeNull();
    expect(writes).toHaveLength(2);

    lease = "verified-3";
    const focusCapture = startGamepadCapture({ ...options, focused: () => focused });
    expect(focusCapture).not.toBeNull();
    focused = false;
    clock.tick();
    expect(clock.callback).toBeNull();

    focused = true;
    const replacementCapture = startGamepadCapture({ ...options, focused: () => focused });
    expect(replacementCapture).not.toBeNull();
    device = pad({ id: "replacement-at-same-index" });
    clock.tick();
    expect(clock.callback).toBeNull();

    device = pad();
    const mappingCapture = startGamepadCapture({ ...options, focused: () => focused });
    expect(mappingCapture).not.toBeNull();
    device = pad({ mapping: "" });
    clock.tick();
    expect(clock.callback).toBeNull();
    capture.stop(); // idempotent disposal after an automatic stop
  });
});
