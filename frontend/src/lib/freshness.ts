/**
 * A reading older than this is no longer shown as the current heart rate.
 * Pulsoid sends about once a second, so 30 s of silence means the sensor or
 * the pipeline has stopped, not that the user is between beats.
 */
export const STALE_AFTER_SECS = 30;

/** Seconds since `recordedAt`, clamped at zero for minor clock skew. */
export function readingAge(recordedAt: number, now: number): number {
  return Math.max(0, now - recordedAt);
}

export function isStale(recordedAt: number, now: number): boolean {
  return readingAge(recordedAt, now) >= STALE_AFTER_SECS;
}

/**
 * Label for a stale reading: relative within the hour, clock time after.
 *
 * - under 1 min: "1分以内"
 * - under 1 h:   "N分前"
 * - otherwise:   "最終: HH:MM" (in `timeZone` when given)
 */
export function formatStaleAge(
  recordedAt: number,
  now: number,
  timeZone?: string,
): string {
  const age = readingAge(recordedAt, now);
  if (age < 60) return "1分以内";
  if (age < 3600) return `${Math.floor(age / 60)}分前`;
  const time = new Date(recordedAt * 1000).toLocaleTimeString("ja-JP", {
    timeZone,
    hour: "2-digit",
    minute: "2-digit",
  });
  return `最終: ${time}`;
}
