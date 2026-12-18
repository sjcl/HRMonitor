import { ChevronLeft, ChevronRight, Radio } from "lucide-react";
import { type KeyboardEvent, type PointerEvent, useRef } from "react";
import { formatWindowLabel } from "@/components/charts/chart-kit";
import { Button } from "@/components/ui/button";
import type { TimeWindow } from "@/hooks/use-time-window";
import { cn } from "@/lib/utils";

/**
 * ← / window label / → / Live. Lives in the card header, outside the plot,
 * so it stays reachable when the window it moved to is empty.
 * One click moves half a window (the previous trace stays half on screen);
 * Shift+click moves a whole window.
 */
export function TimeNav({
  window: w,
  className,
}: {
  window: TimeWindow;
  className?: string;
}) {
  return (
    <div className={cn("flex items-center gap-1.5", className)}>
      <Button
        variant="outline"
        size="icon-sm"
        onClick={(e) => w.shift(-1, e.shiftKey ? 1 : 0.5)}
        aria-label="過去へ移動"
        title="過去へ (Shift+クリックで 1 画面分)"
      >
        <ChevronLeft />
      </Button>
      <span
        className="min-w-[8.5rem] px-1 text-center text-xs font-medium text-secondary-foreground tabular-nums"
        aria-live="polite"
        data-testid="time-window-label"
      >
        {formatWindowLabel(w.start, w.end)}
      </span>
      <Button
        variant="outline"
        size="icon-sm"
        onClick={(e) => w.shift(1, e.shiftKey ? 1 : 0.5)}
        disabled={w.isLive}
        aria-label="現在へ移動"
        title="現在へ (Shift+クリックで 1 画面分)"
      >
        <ChevronRight />
      </Button>
      {!w.isLive && (
        <Button variant="secondary" size="sm" onClick={w.goLive}>
          <Radio aria-hidden="true" />
          Live に戻る
        </Button>
      )}
    </div>
  );
}

/** Pixels the pointer must travel before a press becomes a drag (a plain
 *  click or a tiny wobble keeps Recharts' tooltip behaviour). */
export const DRAG_THRESHOLD_PX = 5;

/**
 * Horizontal space the plot itself takes inside the chart container: the
 * Y axis (44 px) and the chart margins (left -12, right 8) are not part of
 * the time axis, so a drag across them maps to no time.
 */
export const PLOT_INSET_PX = 40;

/**
 * Seconds a drag of `dx` pixels moves the window. Dragging the trace to the
 * right reveals the past, as on a map: positive `dx` → negative delta.
 */
export function dragDeltaSeconds(
  dx: number,
  plotWidth: number,
  seconds: number,
): number {
  if (plotWidth <= 0) return 0;
  return (-dx / plotWidth) * seconds;
}

/**
 * Clamp a drag so the window's right edge cannot pass now: `forwardSeconds`
 * is how far the window can still move forward (0 while live).
 */
export function clampDragPx(
  dx: number,
  forwardSeconds: number,
  plotWidth: number,
  seconds: number,
): number {
  const maxLeft =
    forwardSeconds > 0 ? (forwardSeconds / seconds) * plotWidth : 0;
  return dx < -maxLeft ? 0 - maxLeft : dx;
}

type DragState = {
  pointerId: number;
  x0: number;
  dx: number;
  active: boolean;
  plotWidth: number;
  forwardSeconds: number;
};

/**
 * Props for the plot container plus a ref for the element that slides.
 *
 * - Focusable; ← / → move the window (Shift for a whole window).
 * - Horizontal drag pans: the plot slides with the pointer (a CSS transform,
 *   no React re-render per move) and, on release, the window moves by the
 *   matching time. The query's `placeholderData` keeps the old trace on
 *   screen at its new position while the new window loads, so the drop
 *   is seamless. `touch-action: pan-y` leaves vertical page scrolling to
 *   the browser on touch screens.
 */
export function useChartNav(w: TimeWindow, plotInset = PLOT_INSET_PX) {
  const panRef = useRef<HTMLDivElement>(null);
  const drag = useRef<DragState | null>(null);

  const end = (el: HTMLElement, commit: boolean) => {
    const d = drag.current;
    drag.current = null;
    if (panRef.current) panRef.current.style.transform = "";
    delete el.dataset.dragging;
    if (!d?.active || !commit) return;
    const delta = dragDeltaSeconds(d.dx, d.plotWidth, w.range.seconds);
    if (Math.abs(delta) >= 1) w.shiftBy(delta);
  };

  const containerProps = {
    tabIndex: 0,
    role: "group",
    "aria-label":
      "心拍グラフ。左右の矢印キーまたはドラッグで表示する時間を移動",
    onKeyDown: (e: KeyboardEvent) => {
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        w.shift(-1, e.shiftKey ? 1 : 0.5);
      } else if (e.key === "ArrowRight" && !w.isLive) {
        e.preventDefault();
        w.shift(1, e.shiftKey ? 1 : 0.5);
      }
    },
    onPointerDown: (e: PointerEvent<HTMLElement>) => {
      // A press that never passed the threshold has no pointer capture, so
      // its pointerup can land outside the plot and never reach us: let a
      // new press replace such a stale, unconfirmed state.
      if (e.button !== 0 || drag.current?.active) return;
      // Leave links and buttons inside the plot (the empty state's action)
      // to their click; a small wobble must not turn it into a drag.
      if ((e.target as HTMLElement).closest("a, button")) return;
      drag.current = {
        pointerId: e.pointerId,
        x0: e.clientX,
        dx: 0,
        active: false,
        plotWidth: e.currentTarget.clientWidth - plotInset,
        forwardSeconds: w.isLive ? 0 : Date.now() / 1000 - w.end,
      };
    },
    onPointerMove: (e: PointerEvent<HTMLElement>) => {
      const d = drag.current;
      if (!d || e.pointerId !== d.pointerId || d.plotWidth <= 0) return;
      const raw = e.clientX - d.x0;
      if (!d.active) {
        if (Math.abs(raw) < DRAG_THRESHOLD_PX) return;
        d.active = true;
        e.currentTarget.setPointerCapture?.(e.pointerId);
        e.currentTarget.dataset.dragging = "";
      }
      d.dx = clampDragPx(raw, d.forwardSeconds, d.plotWidth, w.range.seconds);
      if (panRef.current)
        panRef.current.style.transform = `translateX(${d.dx}px)`;
    },
    onPointerUp: (e: PointerEvent<HTMLElement>) => {
      if (drag.current?.pointerId === e.pointerId) end(e.currentTarget, true);
    },
    onPointerCancel: (e: PointerEvent<HTMLElement>) => {
      if (drag.current?.pointerId === e.pointerId) end(e.currentTarget, false);
    },
    // Capture lost mid-drag (Alt+Tab, an OS gesture, the element re-rendered
    // away): drop the drag without moving, and clear the transform.
    // pointerup also releases capture, but runs first and has already
    // cleared `drag.current`, so a normal drop is not cancelled here.
    onLostPointerCapture: (e: PointerEvent<HTMLElement>) => {
      if (drag.current?.pointerId === e.pointerId) end(e.currentTarget, false);
    },
    className: cn(
      "relative cursor-grab touch-pan-y overflow-hidden rounded-lg outline-none select-none",
      "focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-card",
      // Hide the hover tooltip while the trace is being dragged.
      "data-[dragging]:cursor-grabbing [&[data-dragging]_.recharts-tooltip-wrapper]:invisible! [&[data-dragging]_.recharts-tooltip-cursor]:invisible [&[data-dragging]_.recharts-active-dot]:invisible",
    ),
  };

  return { containerProps, panRef };
}
