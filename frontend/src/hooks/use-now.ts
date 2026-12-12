import { useEffect, useState } from "react";

const nowSecs = () => Math.floor(Date.now() / 1000);

/**
 * Current Unix time in seconds, refreshed every `intervalMs` (default 10 s).
 *
 * Coarse on purpose: it only drives "how old is this reading" labels, whose
 * thresholds are 30 s and whole minutes, so ticking every second would just
 * re-render the page ten times as often for no visible change.
 */
export function useNow(intervalMs = 10_000): number {
  const [now, setNow] = useState(nowSecs);

  useEffect(() => {
    const tick = () => setNow(nowSecs());
    // Re-read the clock as soon as the interval changes: a caller switching
    // from a slow tick to a fast one (e.g. back to a live chart) must not
    // keep showing a time up to one old interval stale. On mount this is a
    // no-op re-render-wise, since React drops an unchanged state.
    const first = setTimeout(tick, 0);
    const id = setInterval(tick, intervalMs);
    return () => {
      clearTimeout(first);
      clearInterval(id);
    };
  }, [intervalMs]);

  return now;
}
