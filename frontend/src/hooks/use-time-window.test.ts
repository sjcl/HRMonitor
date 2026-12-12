import { describe, expect, it } from "vitest";
import { nextWindowEnd, zoomWindowEnd } from "./use-time-window";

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
