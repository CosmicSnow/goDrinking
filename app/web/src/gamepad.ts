/**
 * Local viewer-side Gamepad API capture. Browser permission/user activation and
 * runtime availability vary. Call start only after explicit local consent and
 * a verified remote lease; this module never grants leases or installs global
 * listeners.
 */

export interface GamepadWireState {
  /** Bits 0..16 correspond to WHATWG standard mapping button indexes. */
  buttons: number;
  /** [left x, left y, right x, right y], signed symmetric ±32767. */
  axes: [number, number, number, number];
  /** Standard mapping button 6/7 analog values, 0..32767. */
  triggers: [number, number];
}

export function normalizeGamepad(gamepad: Gamepad): GamepadWireState | null {
  if (gamepad.mapping !== "standard" || !gamepad.connected ||
      gamepad.axes.length < 4 || gamepad.buttons.length < 17) return null;
  const axes = gamepad.axes.slice(0, 4);
  const triggerValues = [gamepad.buttons[6]?.value, gamepad.buttons[7]?.value];
  if (axes.some((v) => !Number.isFinite(v)) ||
      triggerValues.some((v) => !Number.isFinite(v)) ||
      gamepad.buttons.slice(0, 17).some((button) => !Number.isFinite(button.value))) {
    return null;
  }
  let buttons = 0;
  for (let i = 0; i < 17; i += 1) {
    const button = gamepad.buttons[i];
    if (button.pressed || button.value >= 0.5) buttons |= 1 << i;
  }
  const signed = (value: number) =>
    Math.round(Math.max(-1, Math.min(1, value)) * 32767);
  const trigger = (value: number) =>
    Math.round(Math.max(0, Math.min(1, value)) * 32767);
  return {
    buttons,
    axes: [signed(axes[0]), signed(axes[1]), signed(axes[2]), signed(axes[3])],
    triggers: [trigger(triggerValues[0]), trigger(triggerValues[1])],
  };
}

export interface GamepadCaptureScheduler {
  setInterval(callback: () => void, delayMs: number): unknown;
  clearInterval(handle: unknown): void;
}

export interface GamepadCaptureOptions {
  index: number;
  /** Must return the same verified lease token until it is revoked/replaced. */
  verifiedLease: () => string | null;
  send: (state: GamepadWireState, lease: string) => Promise<void>;
  getGamepads: () => ArrayLike<Gamepad | null>;
  visible: () => boolean;
  focused: () => boolean;
  scheduler: GamepadCaptureScheduler;
  intervalMs?: number;
  /** Send one neutral snapshot on explicit stop only while lease remains valid. */
  neutralOnStop?: boolean;
  onStop?: () => void;
}

export interface GamepadCapture {
  stop(): void;
}

/**
 * Bounded full-state sampler (30–60 Hz by default). It sends at most one async
 * write at a time and coalesces intervening samples to the newest state.
 * Disposal, focus/visibility loss, lease change, unplug, index replacement, or
 * mapping change fail closed. No browser globals are read except through the
 * injected seams.
 */
export function startGamepadCapture(options: GamepadCaptureOptions): GamepadCapture | null {
  const intervalMs = Math.max(17, Math.min(33, options.intervalMs ?? 25));
  const lease = options.verifiedLease();
  if (!lease || !options.visible() || !options.focused()) return null;
  const initial = options.getGamepads()[options.index];
  if (!initial || !initial.connected || initial.mapping !== "standard" ||
      !normalizeGamepad(initial)) return null;
  const identity = { id: initial.id, index: initial.index, mapping: initial.mapping };
  let stopped = false;
  let inFlight = false;
  let pending: GamepadWireState | null = null;
  let neutralPending = false;
  const neutralize = () => {
    if (options.verifiedLease() === lease) {
      void options.send({ buttons: 0, axes: [0, 0, 0, 0], triggers: [0, 0] }, lease).catch(() => {});
    }
  };
  let handle: unknown;

  const environmentValid = () =>
    !stopped && options.verifiedLease() === lease &&
    options.visible() && options.focused();
  const sendLatest = async (state: GamepadWireState) => {
    inFlight = true;
    try {
      if (environmentValid()) await options.send(state, lease);
    } catch {
      stop();
    } finally {
      inFlight = false;
      if (neutralPending) neutralize();
      if (!stopped && pending) {
        const next = pending;
        pending = null;
        void sendLatest(next);
      }
    }
  };
  const stop = () => {
    if (stopped) return;
    stopped = true;
    options.scheduler.clearInterval(handle);
    pending = null;
    if (options.neutralOnStop && options.verifiedLease() === lease) {
      if (inFlight) neutralPending = true;
      else neutralize();
    }
    options.onStop?.();
  };
  const tick = () => {
    if (!environmentValid()) {
      stop();
      return;
    }
    let current: Gamepad | null;
    try {
      current = options.getGamepads()[options.index];
    } catch {
      stop();
      return;
    }
    if (!current || !current.connected || current.id !== identity.id ||
        current.index !== identity.index || current.mapping !== identity.mapping) {
      stop();
      return;
    }
    const state = normalizeGamepad(current);
    if (!state) {
      stop();
      return;
    }
    if (inFlight) pending = state;
    else void sendLatest(state);
  };
  handle = options.scheduler.setInterval(tick, intervalMs);
  return { stop };
}
