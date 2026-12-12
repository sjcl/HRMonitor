import { describe, expect, it } from "vitest";
import { zoneFor } from "./zones";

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
