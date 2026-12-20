import { useQuery } from "@tanstack/react-query";
import {
  Activity,
  AlertTriangle,
  CalendarDays,
  ChevronLeft,
  ChevronRight,
  RotateCw,
} from "lucide-react";
import { memo, useId, useMemo, useState } from "react";
import {
  Area,
  CartesianGrid,
  ComposedChart,
  Line,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import {
  AXIS_PROPS,
  type AxisMode,
  AxisModeToggle,
  ChartSkeleton,
  computeYDomain,
  GRID_PROPS,
  renderZoneBands,
  TooltipCard,
  TooltipRow,
  ZoneRow,
} from "@/components/charts/chart-kit";
import { EmptyState } from "@/components/page";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { getDailyStats, getMinuteStatsByDate } from "@/lib/api";
import {
  addDays,
  formatDateDisplay,
  getDateBoundsMs,
  todayInTz,
} from "@/lib/dates";
import { cn } from "@/lib/utils";
import { useZones, zoneFor } from "@/lib/zones";

const LINE = "#fb7185";

function formatTimeMs(ms: number, tz: string): string {
  return new Date(ms).toLocaleTimeString("ja-JP", {
    hour: "2-digit",
    minute: "2-digit",
    timeZone: tz,
  });
}

export const DailyStats = memo(function DailyStats({
  userId,
  timezone,
}: {
  userId: string;
  timezone: string;
}) {
  const [selectedDate, setSelectedDate] = useState(() => todayInTz(timezone));
  const [axisMode, setAxisMode] = useState<AxisMode>("auto");
  const dateInputId = useId();

  const today = todayInTz(timezone);
  const isToday = selectedDate === today;

  const {
    data: dailyStats,
    refetch: refetchStats,
    isFetching: isFetchingStats,
    isPending: isPendingStats,
  } = useQuery({
    queryKey: ["daily-stats", userId, timezone, selectedDate],
    queryFn: () => getDailyStats(userId, selectedDate),
    refetchOnWindowFocus: false,
  });

  const {
    data: records,
    isLoading,
    isError,
    error,
    refetch: refetchRecords,
    isFetching: isFetchingRecords,
  } = useQuery({
    queryKey: ["daily-minute-stats", userId, timezone, selectedDate],
    queryFn: () => getMinuteStatsByDate(userId, selectedDate),
    refetchOnWindowFocus: false,
  });

  const isRefreshing = isFetchingStats || isFetchingRecords;
  const handleRefresh = () => {
    refetchStats();
    refetchRecords();
  };

  const [dayStartMs, dayEndMs] = useMemo(
    () => getDateBoundsMs(selectedDate, timezone),
    [selectedDate, timezone],
  );

  const dayTicks = useMemo(() => {
    const ticks: number[] = [];
    for (let t = dayStartMs; t <= dayEndMs; t += 3 * 3600 * 1000) ticks.push(t);
    return ticks;
  }, [dayStartMs, dayEndMs]);

  const chartData = useMemo(
    () =>
      (records ?? [])
        .slice()
        .sort((a, b) => a.timestamp - b.timestamp)
        .map((r) => ({
          time: r.timestamp * 1000,
          avg_bpm: Math.round(r.avg_bpm * 10) / 10,
          min_bpm: r.min_bpm,
          max_bpm: r.max_bpm,
          bpmRange: [r.min_bpm, r.max_bpm] as [number, number],
        })),
    [records],
  );

  const zones = useZones();
  const yDomain = useMemo(
    () =>
      computeYDomain(
        chartData.flatMap((d) => [d.min_bpm, d.max_bpm]),
        axisMode,
      ),
    [chartData, axisMode],
  );

  return (
    <Card>
      <CardHeader className="items-center">
        <div>
          <CardTitle>日次統計</CardTitle>
          <p className="mt-0.5 text-xs text-muted-foreground">
            {timezone} の 0 時〜24 時
          </p>
        </div>
        <AxisModeToggle value={axisMode} onChange={setAxisMode} />
      </CardHeader>

      <CardContent className="space-y-5">
        {/* Day navigator */}
        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="outline"
            size="icon-sm"
            onClick={() => setSelectedDate((d) => addDays(d, -1))}
            aria-label="前の日"
          >
            <ChevronLeft />
          </Button>
          <label
            htmlFor={dateInputId}
            className="relative inline-flex h-8 min-w-0 flex-1 cursor-pointer items-center justify-center gap-2 rounded-md border border-input px-3 text-sm font-medium tabular-nums transition-colors hover:bg-accent sm:flex-none sm:min-w-56"
          >
            <CalendarDays
              className="size-4 text-muted-foreground"
              aria-hidden="true"
            />
            {formatDateDisplay(selectedDate)}
            <input
              id={dateInputId}
              type="date"
              aria-label="日付を選択"
              value={selectedDate}
              max={today}
              onChange={(e) => {
                if (e.target.value) setSelectedDate(e.target.value);
              }}
              // Invisible but still the click target, so the native picker
              // (and mobile date wheel) opens from the styled label.
              className="absolute inset-0 cursor-pointer opacity-0 [color-scheme:dark] [&::-webkit-calendar-picker-indicator]:absolute [&::-webkit-calendar-picker-indicator]:inset-0 [&::-webkit-calendar-picker-indicator]:size-full [&::-webkit-calendar-picker-indicator]:cursor-pointer"
            />
          </label>
          <Button
            variant="outline"
            size="icon-sm"
            onClick={() => !isToday && setSelectedDate((d) => addDays(d, 1))}
            disabled={isToday}
            aria-label="次の日"
          >
            <ChevronRight />
          </Button>
          <div className="ml-auto flex items-center gap-2">
            {isToday ? (
              <Button
                variant="ghost"
                size="sm"
                onClick={handleRefresh}
                disabled={isRefreshing}
                aria-label="再読み込み"
              >
                <RotateCw
                  className={cn(isRefreshing && "animate-spin")}
                  aria-hidden="true"
                />
                <span className="hidden sm:inline">更新</span>
              </Button>
            ) : (
              <Button
                variant="secondary"
                size="sm"
                onClick={() => setSelectedDate(today)}
              >
                今日へ戻る
              </Button>
            )}
          </div>
        </div>

        {/* KPI cards */}
        <dl className="grid grid-cols-2 gap-2 sm:grid-cols-4 sm:gap-3">
          <Kpi
            label="平均"
            value={dailyStats ? dailyStats.avg_bpm.toFixed(1) : undefined}
            bpm={dailyStats?.avg_bpm}
            pending={isPendingStats}
          />
          <Kpi
            label="最小"
            value={dailyStats?.min_bpm}
            bpm={dailyStats?.min_bpm}
            pending={isPendingStats}
          />
          <Kpi
            label="最大"
            value={dailyStats?.max_bpm}
            bpm={dailyStats?.max_bpm}
            pending={isPendingStats}
          />
          <Kpi
            label="記録数"
            value={dailyStats?.count.toLocaleString("ja-JP")}
            unit="件"
            pending={isPendingStats}
          />
        </dl>

        {/* 24h chart */}
        {isLoading ? (
          <ChartSkeleton height={260} />
        ) : isError ? (
          <EmptyState
            icon={<AlertTriangle />}
            tone="error"
            title="グラフを読み込めませんでした"
            description={(error as Error)?.message}
            className="h-[260px]"
          />
        ) : chartData.length === 0 ? (
          <EmptyState
            icon={<Activity />}
            title="この日の心拍データはありません"
            className="h-[260px]"
          />
        ) : (
          <div className="-mx-3 sm:-mx-1">
            <ResponsiveContainer width="100%" height={260}>
              <ComposedChart
                data={chartData}
                margin={{ top: 8, right: 8, bottom: 0, left: -12 }}
              >
                <CartesianGrid {...GRID_PROPS} />
                {renderZoneBands(yDomain, zones)}
                <XAxis
                  dataKey="time"
                  type="number"
                  domain={[dayStartMs, dayEndMs]}
                  ticks={dayTicks}
                  tickFormatter={(ms: number) => formatTimeMs(ms, timezone)}
                  {...AXIS_PROPS}
                />
                <YAxis
                  domain={yDomain}
                  allowDataOverflow
                  {...AXIS_PROPS}
                  width={44}
                />
                <Tooltip
                  cursor={{
                    stroke: "rgb(255 255 255 / 0.2)",
                    strokeDasharray: "3 3",
                  }}
                  content={({ active, payload }) => {
                    if (!active || !payload?.length) return null;
                    const d = payload[0]?.payload;
                    if (!d) return null;
                    return (
                      <TooltipCard title={formatTimeMs(d.time, timezone)}>
                        <TooltipRow
                          color={LINE}
                          label="平均"
                          value={`${d.avg_bpm} BPM`}
                          strong
                        />
                        <TooltipRow label="最小" value={`${d.min_bpm} BPM`} />
                        <TooltipRow label="最大" value={`${d.max_bpm} BPM`} />
                        <ZoneRow bpm={d.avg_bpm} />
                      </TooltipCard>
                    );
                  }}
                />
                <Area
                  type="monotone"
                  dataKey="bpmRange"
                  fill={LINE}
                  fillOpacity={0.18}
                  stroke="none"
                  isAnimationActive={false}
                  tooltipType="none"
                />
                <Line
                  type="monotone"
                  dataKey="avg_bpm"
                  stroke={LINE}
                  strokeWidth={1.75}
                  dot={false}
                  activeDot={{ r: 4, strokeWidth: 0 }}
                  isAnimationActive={false}
                />
              </ComposedChart>
            </ResponsiveContainer>
          </div>
        )}
      </CardContent>
    </Card>
  );
});

function Kpi({
  label,
  value,
  bpm,
  unit = "BPM",
  pending,
}: {
  label: string;
  value: string | number | undefined;
  bpm?: number;
  unit?: string;
  pending: boolean;
}) {
  const zones = useZones();
  const color =
    bpm !== undefined
      ? zoneFor(bpm, zones).text
      : value !== undefined
        ? "text-foreground"
        : "text-zinc-500";
  return (
    <div className="rounded-lg border bg-white/[0.02] px-3 py-2.5">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd className="mt-1 flex items-baseline gap-1">
        {pending ? (
          <Skeleton className="h-7 w-14" />
        ) : (
          <>
            <span className={cn("text-2xl font-semibold tabular-nums", color)}>
              {value ?? "—"}
            </span>
            <span className="text-xs text-subtle-foreground">{unit}</span>
          </>
        )}
      </dd>
    </div>
  );
}
