import { describe, expect, it } from "vitest";
import {
  computeWindowTicks,
  computeYDomain,
  FIXED_DOMAIN,
  formatWindowLabel,
} from "./chart-kit";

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

describe("computeWindowTicks", () => {
  it("spans the window regardless of data", () => {
    expect(computeWindowTicks(0, 1000, 6)).toEqual([
      0, 200, 400, 600, 800, 1000,
    ]);
  });
});

describe("formatWindowLabel", () => {
  const tz = "Asia/Tokyo";
  // 2026-12-12 13:00 JST = 04:00 UTC
  const t = (iso: string) => Date.parse(iso) / 1000;
  const today = new Date("2026-12-12T06:00:00Z");

  it("shows only times for a window today", () => {
    expect(
      formatWindowLabel(
        t("2026-12-12T04:00:00Z"),
        t("2026-12-12T05:00:00Z"),
        tz,
        today,
      ),
    ).toBe("13:00 – 14:00");
  });

  it("adds the date on an earlier day", () => {
    expect(
      formatWindowLabel(
        t("2026-12-11T04:00:00Z"),
        t("2026-12-11T05:00:00Z"),
        tz,
        today,
      ),
    ).toBe("12/11 13:00 – 14:00");
  });

  it("dates both ends across midnight", () => {
    expect(
      formatWindowLabel(
        t("2026-12-11T14:00:00Z"),
        t("2026-12-11T20:00:00Z"),
        tz,
        today,
      ),
    ).toBe("12/11 23:00 – 12/12 05:00");
  });
});
