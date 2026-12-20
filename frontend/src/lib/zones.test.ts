import { describe, expect, it } from "vitest";
import type { HeartRateZoneSettings } from "./api";
import {
  buildZones,
  DEFAULT_ZONE_SETTINGS,
  validateZoneSettings,
  ZONES,
  zoneFor,
} from "./zones";

describe("zoneFor", () => {
  it.each([
    [55, "rest"],
    [79, "rest"],
    [80, "normal"],
    [109, "normal"],
    [110, "aerobic"],
    [149, "aerobic"],
    [150, "peak"],
    [240, "peak"],
    [999, "peak"],
  ])("%i BPM is %s", (bpm, id) => {
    expect(zoneFor(bpm).id).toBe(id);
  });
});

describe("buildZones", () => {
  it("uses the user's labels and boundaries", () => {
    const zones = buildZones({
      labels: ["のんびり", "ふつう", "がんばり", "限界"],
      thresholds: [65, 95, 140],
    });
    expect(zones.map((z) => [z.label, z.min, z.max])).toEqual([
      ["のんびり", 0, 65],
      ["ふつう", 65, 95],
      ["がんばり", 95, 140],
      ["限界", 140, 260],
    ]);
    expect(zoneFor(64, zones).label).toBe("のんびり");
    expect(zoneFor(95, zones).id).toBe("aerobic");
    expect(zoneFor(300, zones).label).toBe("限界");
  });

  it("falls back to the defaults", () => {
    expect(buildZones(null)).toEqual(ZONES);
    expect(ZONES.map((z) => z.label)).toEqual(DEFAULT_ZONE_SETTINGS.labels);
  });
});

describe("validateZoneSettings", () => {
  const labels = ["a", "b", "c", "d"] as [string, string, string, string];
  it.each([
    [{ labels, thresholds: [80, 110, 150] }, null],
    [{ labels, thresholds: [30, 31, 250] }, null],
    [{ labels: ["a", " ", "c", "d"], thresholds: [80, 110, 150] }, "名"],
    [
      { labels: ["a", "b".repeat(17), "c", "d"], thresholds: [80, 110, 150] },
      "名",
    ],
    [{ labels, thresholds: [29, 110, 150] }, "整数"],
    [{ labels, thresholds: [80, 110.5, 150] }, "整数"],
    [{ labels, thresholds: [80, 80, 150] }, "低い順"],
  ] as const)("%j → %s", (settings, expected) => {
    const result = validateZoneSettings(
      settings as unknown as HeartRateZoneSettings,
    );
    if (expected === null) expect(result).toBeNull();
    else expect(result).toContain(expected);
  });
});
