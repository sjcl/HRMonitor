import { describe, expect, it } from "vitest";
import { FIXED_DOMAIN, computeYDomain } from "./chart-kit";

describe("computeYDomain", () => {
  it("returns the fixed 40–200 axis in fixed mode", () => {
    expect(computeYDomain([62, 74], "fixed")).toEqual(FIXED_DOMAIN);
  });

  it("falls back to the fixed axis with no data", () => {
    expect(computeYDomain([], "auto")).toEqual(FIXED_DOMAIN);
  });

  it("fits the data with ±10 BPM, snapped to 5", () => {
    expect(computeYDomain([58, 121], "auto")).toEqual([45, 135]);
  });

  it("keeps at least a 30 BPM span so small wobbles stay small", () => {
    const [lo, hi] = computeYDomain([70, 71], "auto");
    expect(hi - lo).toBeGreaterThanOrEqual(30);
    expect(lo).toBeLessThanOrEqual(60);
    expect(hi).toBeGreaterThanOrEqual(81);
  });
});
