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
    const id = setInterval(() => setNow(nowSecs()), intervalMs);
    return () => clearInterval(id);
  }, [intervalMs]);

  return now;
}
