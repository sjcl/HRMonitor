/** Date helpers for "a calendar day in the user's timezone". */

export function formatDateIso(date: Date, tz: string): string {
  const parts = new Intl.DateTimeFormat("en", {
    timeZone: tz,
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
  }).formatToParts(date);
  const y = parts.find((p) => p.type === "year")!.value;
  const m = parts.find((p) => p.type === "month")!.value;
  const d = parts.find((p) => p.type === "day")!.value;
  return `${y}-${m}-${d}`;
}

export function todayInTz(tz: string): string {
  return formatDateIso(new Date(), tz);
}

export function addDays(dateStr: string, days: number): string {
  const [y, m, d] = dateStr.split("-").map(Number);
  const date = new Date(y, m - 1, d + days);
  const yy = date.getFullYear();
  const mm = String(date.getMonth() + 1).padStart(2, "0");
  const dd = String(date.getDate()).padStart(2, "0");
  return `${yy}-${mm}-${dd}`;
}

/** [start, end) of `dateStr` in `tz`, as epoch milliseconds. */
export function getDateBoundsMs(dateStr: string, tz: string): [number, number] {
  const [y, m, d] = dateStr.split("-").map(Number);
  const formatter = new Intl.DateTimeFormat("en-US", {
    timeZone: tz,
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  });

  // Walk a local-midnight guess to midnight in the target timezone.
  const findMidnight = (targetY: number, targetM: number, targetD: number) => {
    let guess = new Date(targetY, targetM - 1, targetD).getTime();
    for (let i = 0; i < 3; i++) {
      const parts = formatter.formatToParts(new Date(guess));
      const h = Number(parts.find((p) => p.type === "hour")!.value);
      const min = Number(parts.find((p) => p.type === "minute")!.value);
      const s = Number(parts.find((p) => p.type === "second")!.value);
      guess -= (h * 3600 + min * 60 + s) * 1000;
      const check = formatter.formatToParts(new Date(guess));
      const checkD = Number(check.find((p) => p.type === "day")!.value);
      const checkM = Number(check.find((p) => p.type === "month")!.value);
      if (checkD === targetD && checkM === targetM) break;
      if (checkD < targetD || checkM < targetM) guess += 86400000;
    }
    return guess;
  };

  const dayStart = findMidnight(y, m, d);
  const nextDay = new Date(y, m - 1, d + 1);
  const dayEnd = findMidnight(
    nextDay.getFullYear(),
    nextDay.getMonth() + 1,
    nextDay.getDate(),
  );
  return [dayStart, dayEnd];
}

export function formatDateDisplay(dateStr: string): string {
  const [y, m, d] = dateStr.split("-").map(Number);
  return new Date(y, m - 1, d).toLocaleDateString("ja-JP", {
    year: "numeric",
    month: "long",
    day: "numeric",
    weekday: "short",
  });
}

export function formatClock(
  epochSecs: number,
  timeZone?: string,
  seconds = true,
): string {
  return new Date(epochSecs * 1000).toLocaleTimeString("ja-JP", {
    timeZone,
    hour: "2-digit",
    minute: "2-digit",
    ...(seconds ? { second: "2-digit" } : {}),
  });
}
