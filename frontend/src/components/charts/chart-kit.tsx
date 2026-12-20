import type { Query, QueryClient } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { ReferenceArea } from "recharts";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { useZones, type Zone, zoneFor } from "@/lib/zones";

export const PRESETS = [
  { seconds: 600, label: "10m" },
  { seconds: 1800, label: "30m" },
  { seconds: 3600, label: "1h" },
  { seconds: 10800, label: "3h" },
  { seconds: 21600, label: "6h" },
  { seconds: 43200, label: "12h" },
  { seconds: 86400, label: "24h" },
] as const;

export type Preset = (typeof PRESETS)[number];

/** A past window does not change (bar a few seconds of ingest delay), so
 *  "← / →" back over one already seen is served from cache. */
export const PAST_QUERY = {
  refetchInterval: false,
  refetchOnMount: true,
  refetchOnWindowFocus: false,
  refetchOnReconnect: false,
  staleTime: 5 * 60_000,
} as const;

/**
 * `placeholderData` for a period chart: while a new window (or range) loads,
 * keep showing the previous trace instead of flashing a skeleton, so paging
 * back through the past stays readable. Only within the same user / group
 * (key index 1): a different person's data must never stand in.
 */
export function keepWindowData(ownerId: string) {
  return <T,>(
    prev: T | undefined,
    prevQuery?: Query<T, Error, T, readonly unknown[]>,
  ) => (prevQuery?.queryKey[1] === ownerId ? prev : undefined);
}

/**
 * Invalidate every live entry (all ranges) of the given chart queries for one
 * user / group. Live entries of realtime ranges are `staleTime: Infinity` and
 * only topped up by the WebSocket while shown, so any range visited before a
 * trip to the past has a hole for the time spent away, not just the current one.
 */
export function invalidateLiveWindows(
  queryClient: QueryClient,
  prefixes: readonly string[],
  ownerId: string,
) {
  return queryClient.invalidateQueries({
    predicate: ({ queryKey }) =>
      prefixes.includes(queryKey[0] as string) &&
      queryKey[1] === ownerId &&
      queryKey[3] === "live",
  });
}

export type AxisMode = "auto" | "fixed";

export const FIXED_DOMAIN: [number, number] = [40, 200];
const PADDING = 10;
const MIN_SPAN = 30;

/**
 * Y-axis domain for a set of BPM values.
 *
 * "auto" fits the data with ±10 BPM of headroom, snapped to multiples of 5 and
 * never narrower than 30 BPM — so a resting 62–74 trace fills the plot instead
 * of being a flat line at the bottom of a 40–200 axis, without a 1 BPM wobble
 * being blown up into a mountain range. "fixed" is the old 40–200 axis, which
 * is the better choice for comparing across days or people.
 */
export function computeYDomain(
  values: number[],
  mode: AxisMode,
): [number, number] {
  if (mode === "fixed" || values.length === 0) return FIXED_DOMAIN;
  let lo = Math.min(...values) - PADDING;
  let hi = Math.max(...values) + PADDING;
  if (hi - lo < MIN_SPAN) {
    const mid = (hi + lo) / 2;
    lo = mid - MIN_SPAN / 2;
    hi = mid + MIN_SPAN / 2;
  }
  lo = Math.max(20, Math.floor(lo / 5) * 5);
  hi = Math.min(260, Math.ceil(hi / 5) * 5);
  return [lo, hi];
}

export function computeTicks(
  data: Array<{ timestamp: number }>,
  count = 6,
): number[] {
  if (data.length === 0) return [];
  const min = data[0].timestamp;
  const max = data[data.length - 1].timestamp;
  if (min === max) return [min];
  const step = (max - min) / (count - 1);
  return Array.from({ length: count }, (_, i) => min + step * i);
}

/**
 * Evenly spaced ticks across the whole window, independent of the data, so
 * the axis does not shrink when part (or all) of the window has no samples.
 */
export function computeWindowTicks(
  startMs: number,
  endMs: number,
  count = 6,
): number[] {
  if (endMs <= startMs) return [startMs];
  const step = (endMs - startMs) / (count - 1);
  return Array.from({ length: count }, (_, i) => startMs + step * i);
}

function sameLocalDay(a: Date, b: Date, timeZone?: string) {
  const f = (d: Date) => d.toLocaleDateString("ja-JP", { timeZone });
  return f(a) === f(b);
}

/**
 * Header label for a window, e.g. "13:00 – 14:00" today,
 * "12/11 13:00 – 14:00" on an earlier day, "12/11 23:00 – 12/12 05:00"
 * across midnight. The axis ticks show only times for short ranges, so the
 * date has to live here or a past trace loses its day.
 */
export function formatWindowLabel(
  startSecs: number,
  endSecs: number,
  timeZone?: string,
  today: Date = new Date(),
): string {
  const s = new Date(startSecs * 1000);
  const e = new Date(endSecs * 1000);
  const time = (d: Date) =>
    d.toLocaleTimeString("ja-JP", {
      timeZone,
      hour: "2-digit",
      minute: "2-digit",
    });
  const date = (d: Date) =>
    d.toLocaleDateString("ja-JP", {
      timeZone,
      month: "numeric",
      day: "numeric",
    });
  if (!sameLocalDay(s, e, timeZone))
    return `${date(s)} ${time(s)} – ${date(e)} ${time(e)}`;
  if (sameLocalDay(e, today, timeZone)) return `${time(s)} – ${time(e)}`;
  return `${date(s)} ${time(s)} – ${time(e)}`;
}

/** Tick / tooltip label for a timestamp (ms), short or with the date. */
export function makeTimeFormatter(seconds: number, timeZone?: string) {
  const short = seconds <= 10800;
  return (tsMs: number) => {
    const d = new Date(tsMs);
    return short
      ? d.toLocaleTimeString("ja-JP", {
          timeZone,
          hour: "2-digit",
          minute: "2-digit",
          second: seconds <= 1800 ? "2-digit" : undefined,
        })
      : d.toLocaleString("ja-JP", {
          timeZone,
          month: "numeric",
          day: "numeric",
          hour: "2-digit",
          minute: "2-digit",
        });
  };
}

/**
 * Faint horizontal bands for the heart-rate zones, clipped to the domain.
 * Returned as an array (not a component) because Recharts discovers
 * reference areas among the chart's direct children.
 */
export function renderZoneBands(
  domain: [number, number],
  zones: readonly Zone[],
) {
  return zones
    .filter((z) => z.max > domain[0] && z.min < domain[1])
    .map((z) => (
      <ReferenceArea
        key={z.id}
        y1={Math.max(z.min, domain[0])}
        y2={Math.min(z.max, domain[1])}
        fill={z.color}
        fillOpacity={0.045}
        stroke="none"
        ifOverflow="hidden"
      />
    ));
}

export const AXIS_PROPS = {
  stroke: "rgb(255 255 255 / 0.35)",
  tick: { fill: "#a1a1aa", fontSize: 11 },
  tickLine: false,
  axisLine: false,
} as const;

export const GRID_PROPS = {
  stroke: "rgb(255 255 255 / 0.06)",
  vertical: false,
} as const;

/** Gradient ids are document-global; prefix with something unique per chart. */
export function AreaGradient({ id, color }: { id: string; color: string }) {
  return (
    <defs>
      <linearGradient id={id} x1="0" y1="0" x2="0" y2="1">
        <stop offset="0%" stopColor={color} stopOpacity={0.35} />
        <stop offset="100%" stopColor={color} stopOpacity={0} />
      </linearGradient>
    </defs>
  );
}

export function TooltipCard({
  title,
  children,
}: {
  title: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="min-w-[9rem] rounded-lg border border-white/10 bg-popover/95 px-3 py-2 text-xs shadow-xl shadow-black/40 backdrop-blur">
      <div className="mb-1.5 text-muted-foreground tabular-nums">{title}</div>
      <div className="space-y-1">{children}</div>
    </div>
  );
}

export function TooltipRow({
  color,
  label,
  value,
  strong,
}: {
  color?: string;
  label: ReactNode;
  value: ReactNode;
  strong?: boolean;
}) {
  return (
    <div className="flex items-center justify-between gap-4">
      <span className="flex min-w-0 items-center gap-1.5 text-muted-foreground">
        {color && (
          <span
            className="size-2 shrink-0 rounded-full"
            style={{ backgroundColor: color }}
          />
        )}
        <span className="truncate">{label}</span>
      </span>
      <span
        className={
          strong
            ? "font-semibold text-foreground tabular-nums"
            : "text-secondary-foreground tabular-nums"
        }
      >
        {value}
      </span>
    </div>
  );
}

/** Zone label + colour for a BPM, as a tooltip row. */
export function ZoneRow({ bpm }: { bpm: number }) {
  const z = zoneFor(bpm, useZones());
  return <TooltipRow color={z.color} label="ゾーン" value={z.label} />;
}

export function RangeSelect({
  value,
  onChange,
}: {
  value: Preset;
  onChange: (p: Preset) => void;
}) {
  return (
    <ToggleGroup
      type="single"
      value={value.label}
      onValueChange={(v) => {
        const p = PRESETS.find((x) => x.label === v);
        if (p) onChange(p);
      }}
      aria-label="表示期間"
      className="max-w-full overflow-x-auto"
    >
      {PRESETS.map((p) => (
        <ToggleGroupItem
          key={p.label}
          value={p.label}
          aria-label={`過去 ${p.label}`}
        >
          {p.label}
        </ToggleGroupItem>
      ))}
    </ToggleGroup>
  );
}

export function AxisModeToggle({
  value,
  onChange,
}: {
  value: AxisMode;
  onChange: (m: AxisMode) => void;
}) {
  return (
    <ToggleGroup
      type="single"
      value={value}
      onValueChange={(v) => v && onChange(v as AxisMode)}
      aria-label="縦軸の範囲"
    >
      <ToggleGroupItem value="auto" title="データ範囲に合わせる (±10 BPM)">
        自動
      </ToggleGroupItem>
      <ToggleGroupItem value="fixed" title="40–200 BPM に固定">
        固定
      </ToggleGroupItem>
    </ToggleGroup>
  );
}

/** Shown over the previous trace while the next window loads (see `keepWindowData`). */
export function ChartLoadingBadge() {
  return (
    <span
      role="status"
      className="pointer-events-none absolute top-2 right-3 z-10 rounded-full border border-border bg-popover/90 px-2 py-0.5 text-[11px] text-muted-foreground"
    >
      読み込み中…
    </span>
  );
}

export function ChartSkeleton({ height = 300 }: { height?: number }) {
  return (
    <div
      className="relative overflow-hidden rounded-lg"
      style={{ height }}
      role="status"
      aria-label="読み込み中"
    >
      <div className="absolute inset-0 flex flex-col justify-between py-2">
        {Array.from({ length: 5 }, (_, i) => (
          // biome-ignore lint/suspicious/noArrayIndexKey: 固定数の装飾用グリッド線で並び替えは起きない
          <div key={i} className="h-px bg-white/[0.05]" />
        ))}
      </div>
      <div className="absolute inset-x-0 bottom-0 h-2/3 animate-pulse bg-gradient-to-t from-white/[0.04] to-transparent" />
    </div>
  );
}
