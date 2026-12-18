import { useCallback, useState } from "react";
import { PRESETS, type Preset } from "@/components/charts/chart-kit";
import { useNow } from "@/hooks/use-now";

/**
 * How close to now a forward shift has to land to snap back to live: a few
 * seconds pass between pressing ← and →, so "one step back, one step forward"
 * would otherwise stop just short of now in a past window.
 */
export function liveSnapSeconds(seconds: number): number {
  return Math.min(30, seconds * 0.05);
}

/**
 * Right edge after moving a window by `delta` seconds (negative = past):
 * `null` (= live) once it reaches now, or lands within `liveSnapSeconds` of it
 * when moving forward. Pure, so the shift / drag / zoom rules can be tested
 * without rendering.
 */
export function panWindowEnd(
  current: number | null,
  delta: number,
  seconds: number,
  now: number,
): number | null {
  const base = current ?? now;
  const next = Math.floor(base + delta);
  if (next >= now) return null;
  if (delta > 0 && now - next <= liveSnapSeconds(seconds)) return null;
  return next;
}

/** `panWindowEnd` by a fraction of the window (the ← / → buttons and keys). */
export function nextWindowEnd(
  current: number | null,
  seconds: number,
  direction: -1 | 1,
  fraction: number,
  now: number,
): number | null {
  return panWindowEnd(current, direction * fraction * seconds, seconds, now);
}

/**
 * Right edge after switching range while looking at the past: keep the
 * window's centre and change only its width, so the trace being looked at
 * zooms in or out around itself. Reaching now returns to live.
 */
export function zoomWindowEnd(
  current: number | null,
  fromSeconds: number,
  toSeconds: number,
  now: number,
): number | null {
  if (current === null) return null;
  const centre = current - fromSeconds / 2;
  const next = Math.floor(centre + toSeconds / 2);
  return next >= now ? null : next;
}

/**
 * The time window a period chart shows: `[start, end]` in Unix seconds, with
 * a fixed width of `range.seconds`.
 *
 * `windowEnd === null` means live: the right edge follows the clock (or the
 * newest received sample, if the server's clock is a little ahead of ours),
 * re-anchored every couple of seconds so the X axis always spans exactly
 * one range. A number pins the right edge in the past.
 */
export function useTimeWindow(
  latestRecordedAt?: number,
  initial: Preset = PRESETS[2],
) {
  const [range, setRangeState] = useState<Preset>(initial);
  const [windowEnd, setWindowEnd] = useState<number | null>(null);

  const isLive = windowEnd === null;
  const isRealtime = isLive && range.seconds <= 3600;
  // Only live mode needs a moving clock; a past window is static, so tick
  // rarely there (it is only read again for the next shift).
  const now = useNow(isRealtime ? 2_000 : isLive ? 15_000 : 60_000);

  const end = windowEnd ?? Math.max(now, latestRecordedAt ?? 0);
  const start = end - range.seconds;

  const shift = useCallback(
    (direction: -1 | 1, fraction = 0.5) =>
      setWindowEnd((cur) =>
        nextWindowEnd(
          cur,
          range.seconds,
          direction,
          fraction,
          Math.floor(Date.now() / 1000),
        ),
      ),
    [range.seconds],
  );

  /** Move by any number of seconds (negative = past); used by drag panning. */
  const shiftBy = useCallback(
    (delta: number) =>
      setWindowEnd((cur) =>
        panWindowEnd(cur, delta, range.seconds, Math.floor(Date.now() / 1000)),
      ),
    [range.seconds],
  );

  const goLive = useCallback(() => setWindowEnd(null), []);

  const setRange = useCallback(
    (next: Preset) => {
      setWindowEnd((cur) =>
        zoomWindowEnd(
          cur,
          range.seconds,
          next.seconds,
          Math.floor(Date.now() / 1000),
        ),
      );
      setRangeState(next);
    },
    [range.seconds],
  );

  return {
    range,
    setRange,
    windowEnd,
    isLive,
    isRealtime,
    start,
    end,
    shift,
    shiftBy,
    goLive,
  };
}

export type TimeWindow = ReturnType<typeof useTimeWindow>;
