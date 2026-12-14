import { describe, expect, it } from "vitest";
import { canManagePlayTogetherAccess } from "./gamepadEligibility";

describe("Play Together UI eligibility", () => {
  const base = { mock: false, direct: true, sharing: true, codec: "h264" as const };
  it("allows an invited guest who is actively broadcasting H.264 in a direct room", () => {
    expect(canManagePlayTogetherAccess(base)).toBe(true);
  });
  it("allows a direct PyroWave broadcaster", () => {
    expect(canManagePlayTogetherAccess({ ...base, codec: "pyrowave" })).toBe(true);
  });
  it("does not allow an idle creator, central room or browser mock", () => {
    expect(canManagePlayTogetherAccess({ ...base, sharing: false })).toBe(false);
    expect(canManagePlayTogetherAccess({ ...base, direct: false })).toBe(false);
    expect(canManagePlayTogetherAccess({ ...base, mock: true })).toBe(false);
  });
});
