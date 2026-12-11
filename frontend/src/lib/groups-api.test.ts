import { afterEach, describe, expect, it, vi } from "vitest";
import { getGroupHeartRates } from "./groups-api";

function stubFetch(headers: Record<string, string>) {
  vi.stubGlobal(
    "fetch",
    vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      json: async () => [{ user_id: "u1", bpm: 70, timestamp: 1 }],
      headers: new Headers(headers),
    } as unknown as Response),
  );
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("getGroupHeartRates", () => {
  it("reports truncated when the server sets X-Result-Truncated", async () => {
    stubFetch({ "X-Result-Truncated": "true" });
    const r = await getGroupHeartRates("g1", "1h");
    expect(r.truncated).toBe(true);
    expect(r.records).toHaveLength(1);
  });

  it("reports not truncated when the header is absent", async () => {
    stubFetch({});
    const r = await getGroupHeartRates("g1", "1h");
    expect(r.truncated).toBe(false);
  });
});
