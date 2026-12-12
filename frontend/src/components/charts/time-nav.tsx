import type { KeyboardEvent } from "react";
import { ChevronLeft, ChevronRight, Radio } from "lucide-react";
import { Button } from "@/components/ui/button";
import { formatWindowLabel } from "@/components/charts/chart-kit";
import type { TimeWindow } from "@/hooks/use-time-window";
import { cn } from "@/lib/utils";

/**
 * ← / window label / → / Live. Lives in the card header, outside the plot,
 * so it stays reachable when the window it moved to is empty.
 * One click moves half a window (the previous trace stays half on screen);
 * Shift+click moves a whole window.
 */
export function TimeNav({ window: w, className }: { window: TimeWindow; className?: string }) {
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

/**
 * Props for the plot container: focusable, ← / → move the window (Shift for
 * a whole window). Keys only — no drag — so Recharts' hover tooltip is
 * left alone.
 */
export function timeNavKeyProps(w: TimeWindow) {
  return {
    tabIndex: 0,
    role: "group",
    "aria-label": "心拍グラフ。左右の矢印キーで表示する時間を移動",
    onKeyDown: (e: KeyboardEvent) => {
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        w.shift(-1, e.shiftKey ? 1 : 0.5);
      } else if (e.key === "ArrowRight" && !w.isLive) {
        e.preventDefault();
        w.shift(1, e.shiftKey ? 1 : 0.5);
      }
    },
    className:
      "rounded-lg outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-card",
  };
}
