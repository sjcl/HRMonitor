import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import type { TimeWindow } from "@/hooks/use-time-window";
import { clampDragPx, dragDeltaSeconds, useChartNav } from "./time-nav";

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

describe("useChartNav drag", () => {
  function Harness({ w }: { w: TimeWindow }) {
    const { containerProps, panRef } = useChartNav(w);
    return (
      <div {...containerProps} data-testid="plot">
        <div ref={panRef}>
          <button type="button">設定する</button>
        </div>
      </div>
    );
  }

  function setup() {
    const w = {
      isLive: true,
      end: 100_000,
      range: { label: "1h", seconds: 3600 },
      shift: vi.fn(),
      shiftBy: vi.fn(),
    } as unknown as TimeWindow;
    render(<Harness w={w} />);
    const plot = screen.getByTestId("plot");
    // jsdom has no layout: 840 px container → 800 px of plot.
    Object.defineProperty(plot, "clientWidth", { value: 840 });
    return { w, plot };
  }

  const down = (el: Element, x: number) => fireEvent.pointerDown(el, { button: 0, pointerId: 1, clientX: x });
  const move = (el: Element, x: number) => fireEvent.pointerMove(el, { pointerId: 1, clientX: x });
  const up = (el: Element, x: number) => fireEvent.pointerUp(el, { pointerId: 1, clientX: x });

  it("pans by the dragged distance on release", () => {
    const { w, plot } = setup();
    down(plot, 100);
    move(plot, 300);
    expect(plot.dataset.dragging).toBe("");
    up(plot, 300);
    expect(w.shiftBy).toHaveBeenCalledWith(-900);
    expect(plot.dataset.dragging).toBeUndefined();
  });

  it("recovers from a sub-threshold press released outside the plot", () => {
    const { w, plot } = setup();
    down(plot, 100);
    move(plot, 103); // under the threshold, no capture; pointerup lands elsewhere
    // The next press starts a fresh drag from its own position.
    down(plot, 400);
    move(plot, 600);
    up(plot, 600);
    expect(w.shiftBy).toHaveBeenCalledWith(-900);
  });

  it("drops the drag without moving when capture is lost", () => {
    const { w, plot } = setup();
    down(plot, 100);
    move(plot, 300);
    fireEvent.lostPointerCapture(plot, { pointerId: 1 });
    expect(plot.dataset.dragging).toBeUndefined();
    expect((plot.firstElementChild as HTMLElement).style.transform).toBe("");
    up(plot, 300);
    expect(w.shiftBy).not.toHaveBeenCalled();
  });

  it("leaves presses on buttons inside the plot to their click", () => {
    const { w, plot } = setup();
    down(screen.getByRole("button", { name: "設定する" }), 100);
    move(plot, 300);
    up(plot, 300);
    expect(w.shiftBy).not.toHaveBeenCalled();
    expect(plot.dataset.dragging).toBeUndefined();
  });
});
