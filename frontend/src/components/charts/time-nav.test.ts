import { describe, expect, it } from "vitest";
import { clampDragPx, dragDeltaSeconds } from "./time-nav";

describe("dragDeltaSeconds", () => {
  it("maps a full-plot drag to one window, rightward = past", () => {
    expect(dragDeltaSeconds(800, 800, 3600)).toBe(-3600);
    expect(dragDeltaSeconds(-200, 800, 3600)).toBe(900);
  });

  it("is 0 without a measurable plot", () => {
    expect(dragDeltaSeconds(100, 0, 3600)).toBe(0);
  });
});

describe("clampDragPx", () => {
  it("cannot drag toward the future while live", () => {
    expect(clampDragPx(-150, 0, 800, 3600)).toBe(0);
    expect(clampDragPx(150, 0, 800, 3600)).toBe(150);
  });

  it("stops the right edge at now in the past", () => {
    // 900 s of room to the future = a quarter of the plot.
    expect(clampDragPx(-500, 900, 800, 3600)).toBe(-200);
    expect(clampDragPx(-100, 900, 800, 3600)).toBe(-100);
  });
});
