import { describe, expect, it } from "vitest";
import { nextWindowEnd, panWindowEnd, zoomWindowEnd } from "./use-time-window";

const NOW = 100_000;

describe("nextWindowEnd", () => {
  it("steps back half a window from live", () => {
    expect(nextWindowEnd(null, 3600, -1, 0.5, NOW)).toBe(NOW - 1800);
  });

  it("steps a full window with fraction 1", () => {
    expect(nextWindowEnd(50_000, 600, -1, 1, NOW)).toBe(49_400);
  });

  it("forward and back return to the same edge (cache-friendly)", () => {
    const back = nextWindowEnd(50_000, 600, -1, 0.5, NOW)!;
    expect(nextWindowEnd(back, 600, 1, 0.5, NOW)).toBe(50_000);
  });

  it("returns to live on reaching now", () => {
    expect(nextWindowEnd(NOW - 1000, 3600, 1, 0.5, NOW)).toBeNull();
    expect(nextWindowEnd(NOW - 1800, 3600, 1, 0.5, NOW)).toBeNull();
  });

  it("snaps back to live when ← then → lands just short of now", () => {
    const back = nextWindowEnd(null, 3600, -1, 0.5, NOW)!;
    // A couple of seconds pass between the two clicks.
    expect(nextWindowEnd(back, 3600, 1, 0.5, NOW + 2)).toBeNull();
    // Short ranges snap within 5% of the width: 10m → 30 s, 1m → 3 s.
    expect(nextWindowEnd(NOW - 330, 600, 1, 0.5, NOW)).toBeNull();
    expect(nextWindowEnd(NOW - 33, 60, 1, 0.5, NOW)).toBeNull();
    expect(nextWindowEnd(NOW - 34, 60, 1, 0.5, NOW)).toBe(NOW - 4);
  });

  it("does not snap a forward shift that stays clearly in the past", () => {
    expect(nextWindowEnd(NOW - 331, 600, 1, 0.5, NOW)).toBe(NOW - 31);
    expect(nextWindowEnd(NOW - 34, 60, 1, 0.4, NOW)).toBe(NOW - 10);
  });

  it("never snaps a backward shift", () => {
    expect(nextWindowEnd(NOW - 5, 60, -1, 0.05, NOW)).toBe(NOW - 8);
  });
});

describe("zoomWindowEnd", () => {
  it("stays live when live", () => {
    expect(zoomWindowEnd(null, 3600, 1800, NOW)).toBeNull();
  });

  it("keeps the centre when narrowing", () => {
    // 1h ending at 50_000 is centred on 48_200; 30m around it ends at 49_100.
    expect(zoomWindowEnd(50_000, 3600, 1800, NOW)).toBe(49_100);
  });

  it("returns to live when widening would cross now", () => {
    expect(zoomWindowEnd(NOW - 600, 1800, 21_600, NOW)).toBeNull();
  });
});

describe("panWindowEnd", () => {
  it("moves by an arbitrary number of seconds", () => {
    expect(panWindowEnd(50_000, -123.7, 3600, NOW)).toBe(49_876);
    expect(panWindowEnd(null, -900, 3600, NOW)).toBe(NOW - 900);
  });

  it("snaps a forward drag that ends just short of now to live", () => {
    expect(panWindowEnd(NOW - 900, 880, 3600, NOW)).toBeNull();
    expect(panWindowEnd(NOW - 900, 800, 3600, NOW)).toBe(NOW - 100);
  });
});
