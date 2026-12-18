import { describe, expect, it } from "vitest";
import {
  formatStaleAge,
  isStale,
  readingAge,
  STALE_AFTER_SECS,
} from "./freshness";

const NOW = 1_800_000_000;

describe("isStale", () => {
  it("treats readings under 30 s as live", () => {
    expect(isStale(NOW, NOW)).toBe(false);
    expect(isStale(NOW - (STALE_AFTER_SECS - 1), NOW)).toBe(false);
  });

  it("treats readings of 30 s or more as stale", () => {
    expect(isStale(NOW - STALE_AFTER_SECS, NOW)).toBe(true);
    expect(isStale(NOW - 3600, NOW)).toBe(true);
  });

  it("does not go negative when the reading is ahead of the client clock", () => {
    expect(readingAge(NOW + 5, NOW)).toBe(0);
    expect(isStale(NOW + 5, NOW)).toBe(false);
  });
});

describe("formatStaleAge", () => {
  it("says under a minute for 30-59 s", () => {
    expect(formatStaleAge(NOW - 30, NOW)).toBe("1分以内");
    expect(formatStaleAge(NOW - 59, NOW)).toBe("1分以内");
  });

  it("counts whole minutes within the hour", () => {
    expect(formatStaleAge(NOW - 60, NOW)).toBe("1分前");
    expect(formatStaleAge(NOW - 150, NOW)).toBe("2分前");
    expect(formatStaleAge(NOW - 3599, NOW)).toBe("59分前");
  });

  it("switches to the clock time after an hour, in the given time zone", () => {
    // 2027-01-15T03:04:00Z
    const recorded = Date.UTC(2027, 0, 15, 3, 4) / 1000;
    expect(formatStaleAge(recorded, recorded + 3600, "UTC")).toBe(
      "最終: 03:04",
    );
    expect(formatStaleAge(recorded, recorded + 7200, "Asia/Tokyo")).toBe(
      "最終: 12:04",
    );
  });
});
