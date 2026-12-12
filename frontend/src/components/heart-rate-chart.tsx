import { useState, useEffect, useRef, useMemo, useId, type ReactNode } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Activity } from "lucide-react";
import {
  ComposedChart,
  Area,
  Line,
  XAxis,
  YAxis,
  CartesianGrid,
  Tooltip,
  ResponsiveContainer,
} from "recharts";
import { getHeartRates, getMinuteStats } from "@/lib/api";
import type { LatestHeartRate } from "@/lib/ws";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { EmptyState } from "@/components/page";
import {
  AXIS_PROPS,
  AreaGradient,
  AxisModeToggle,
  ChartSkeleton,
  GRID_PROPS,
  PRESETS,
  RangeSelect,
  TooltipCard,
  TooltipRow,
  ZoneRow,
  computeTicks,
  computeYDomain,
  makeTimeFormatter,
  renderZoneBands,
  type AxisMode,
  type Preset,
} from "@/components/charts/chart-kit";

const LINE = "#fb7185";

export function HeartRateChart({
  userId,
  latestHr,
  wsReconnectCount,
  emptyAction,
}: {
  userId: string;
  latestHr?: LatestHeartRate | null;
  wsReconnectCount?: number;
  /** Shown under the empty state (e.g. a link to set up a data source). */
  emptyAction?: ReactNode;
}) {
  const [range, setRange] = useState<Preset>(PRESETS[2]);
  const [axisMode, setAxisMode] = useState<AxisMode>("auto");
  const isRealtime = range.seconds <= 3600;
  const useMinuteStats = range.seconds >= 10800;
  const queryClient = useQueryClient();
  const gradientId = `hr-fill-${useId().replace(/:/g, "")}`;

  const { data: records, isPending: isPendingRaw } = useQuery({
    queryKey: ["heart-rates", userId, range.label],
    queryFn: () => getHeartRates(userId, range.label),
    enabled: !useMinuteStats,
    refetchInterval: isRealtime ? false : 60_000,
    refetchOnMount: isRealtime ? "always" : true,
    refetchOnWindowFocus: isRealtime ? "always" : true,
    refetchOnReconnect: isRealtime ? "always" : true,
    staleTime: isRealtime ? Infinity : undefined,
  });

  const { data: minuteRecords, isPending: isPendingMinute } = useQuery({
    queryKey: ["minute-stats", userId, range.label],
    queryFn: () => getMinuteStats(userId, range.label),
    enabled: useMinuteStats,
    refetchInterval: 60_000,
    refetchOnMount: true,
    refetchOnWindowFocus: true,
    refetchOnReconnect: true,
  });

  const isPending = useMinuteStats ? isPendingMinute : isPendingRaw;

  // Refetch on WS reconnect to fill gaps
  const prevReconnectCount = useRef(wsReconnectCount);
  useEffect(() => {
    if (wsReconnectCount !== undefined && wsReconnectCount !== prevReconnectCount.current) {
      prevReconnectCount.current = wsReconnectCount;
      if (isRealtime) {
        queryClient.invalidateQueries({ queryKey: ["heart-rates", userId, range.label] });
      }
    }
  }, [wsReconnectCount, isRealtime, queryClient, userId, range.label]);

  // WS buffer for realtime mode
  const [wsBuffer, setWsBuffer] = useState<Array<{ timestamp: number; bpm: number }>>([]);

  useEffect(() => {
    setWsBuffer([]);
  }, [range.label, userId]);

  useEffect(() => {
    if (!isRealtime || !latestHr) return;
    const cutoff = Date.now() / 1000 - range.seconds;
    setWsBuffer((prev) => {
      if (prev.length > 0 && prev[prev.length - 1].timestamp === latestHr.recorded_at) return prev;
      const next = [...prev, { timestamp: latestHr.recorded_at, bpm: latestHr.bpm }];
      const firstValid = next.findIndex((p) => p.timestamp >= cutoff);
      return firstValid > 0 ? next.slice(firstValid) : next;
    });
  }, [latestHr, isRealtime, range.seconds]);

  const formatTimestamp = useMemo(() => makeTimeFormatter(range.seconds), [range.seconds]);

  // Merge API + WS data with moving window cutoff (raw mode)
  const rawChartData = useMemo(() => {
    if (useMinuteStats) return [];
    const now = Date.now() / 1000;
    const cutoff = isRealtime ? now - range.seconds : 0;

    const apiPoints = (records ?? []).map((r) => ({ timestamp: r.timestamp, bpm: r.bpm }));
    const apiTimestamps = new Set(apiPoints.map((p) => p.timestamp));
    const uniqueWsPoints = wsBuffer.filter((p) => !apiTimestamps.has(p.timestamp));

    return [...apiPoints, ...uniqueWsPoints]
      .filter((p) => p.timestamp >= cutoff)
      .sort((a, b) => a.timestamp - b.timestamp)
      .map((r) => ({ timestamp: r.timestamp * 1000, bpm: r.bpm }));
  }, [records, wsBuffer, isRealtime, range.seconds, useMinuteStats]);

  // Minute-stats chart data (aggregate mode)
  const minuteChartData = useMemo(() => {
    if (!useMinuteStats) return [];
    return (minuteRecords ?? []).map((r) => ({
      timestamp: r.timestamp * 1000,
      avg_bpm: Math.round(r.avg_bpm * 10) / 10,
      min_bpm: r.min_bpm,
      max_bpm: r.max_bpm,
      bpmRange: [r.min_bpm, r.max_bpm] as [number, number],
    }));
  }, [minuteRecords, useMinuteStats]);

  const chartData = useMinuteStats ? minuteChartData : rawChartData;
  const xTicks = useMemo(() => computeTicks(chartData as Array<{ timestamp: number }>), [chartData]);

  const yDomain = useMemo(() => {
    const values = useMinuteStats
      ? minuteChartData.flatMap((d) => [d.min_bpm, d.max_bpm])
      : rawChartData.map((d) => d.bpm);
    return computeYDomain(values, axisMode);
  }, [useMinuteStats, minuteChartData, rawChartData, axisMode]);

  return (
    <Card>
      <CardHeader className="items-center">
        <div>
          <CardTitle>心拍の推移</CardTitle>
          <p className="mt-0.5 text-xs text-muted-foreground">
            {useMinuteStats ? "1 分ごとの平均と範囲" : isRealtime ? "リアルタイム更新" : "1 分ごとに更新"}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <AxisModeToggle value={axisMode} onChange={setAxisMode} />
          <RangeSelect value={range} onChange={setRange} />
        </div>
      </CardHeader>
      <CardContent className="px-2 pt-4 pb-3 sm:px-4">
        {isPending ? (
          <ChartSkeleton />
        ) : chartData.length === 0 ? (
          <EmptyState
            icon={<Activity />}
            title={`過去 ${range.label} の心拍データはありません`}
            description="データが届くと、ここに波形が表示されます。"
            action={emptyAction}
            className="h-[300px]"
          />
        ) : (
          <ResponsiveContainer width="100%" height={300}>
            <ComposedChart data={chartData as Record<string, unknown>[]} margin={{ top: 8, right: 8, bottom: 0, left: -12 }}>
              <AreaGradient id={gradientId} color={LINE} />
              <CartesianGrid {...GRID_PROPS} />
              {renderZoneBands(yDomain)}
              <XAxis
                dataKey="timestamp"
                type="number"
                domain={["dataMin", "dataMax"]}
                ticks={xTicks}
                tickFormatter={formatTimestamp}
                {...AXIS_PROPS}
                minTickGap={24}
              />
              <YAxis domain={yDomain} allowDataOverflow {...AXIS_PROPS} width={44} />
              <Tooltip
                cursor={{ stroke: "rgb(255 255 255 / 0.2)", strokeDasharray: "3 3" }}
                content={({ active, payload }) => {
                  if (!active || !payload?.length) return null;
                  const d = payload[0]?.payload as Record<string, number> | undefined;
                  if (!d) return null;
                  return useMinuteStats ? (
                    <TooltipCard title={formatTimestamp(d.timestamp)}>
                      <TooltipRow color={LINE} label="平均" value={`${d.avg_bpm} BPM`} strong />
                      <TooltipRow label="最小" value={`${d.min_bpm} BPM`} />
                      <TooltipRow label="最大" value={`${d.max_bpm} BPM`} />
                      <ZoneRow bpm={d.avg_bpm} />
                    </TooltipCard>
                  ) : (
                    <TooltipCard title={formatTimestamp(d.timestamp)}>
                      <TooltipRow color={LINE} label="心拍数" value={`${d.bpm} BPM`} strong />
                      <ZoneRow bpm={d.bpm} />
                    </TooltipCard>
                  );
                }}
              />
              {useMinuteStats ? (
                <>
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
                    strokeWidth={2}
                    dot={false}
                    activeDot={{ r: 4, strokeWidth: 0 }}
                    isAnimationActive={false}
                  />
                </>
              ) : (
                <Area
                  type="monotone"
                  dataKey="bpm"
                  stroke={LINE}
                  strokeWidth={2}
                  fill={`url(#${gradientId})`}
                  baseValue={yDomain[0]}
                  dot={false}
                  activeDot={{ r: 4, strokeWidth: 0, fill: LINE }}
                  isAnimationActive={false}
                />
              )}
            </ComposedChart>
          </ResponsiveContainer>
        )}
      </CardContent>
    </Card>
  );
}
