import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Activity, Eye, EyeOff } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  CartesianGrid,
  Line,
  LineChart,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import {
  AXIS_PROPS,
  type AxisMode,
  AxisModeToggle,
  ChartLoadingBadge,
  ChartSkeleton,
  computeWindowTicks,
  computeYDomain,
  GRID_PROPS,
  invalidateLiveWindows,
  keepWindowData,
  makeTimeFormatter,
  PAST_QUERY,
  RangeSelect,
  renderZoneBands,
  TooltipCard,
  TooltipRow,
} from "@/components/charts/chart-kit";
import { TimeNav, useChartNav } from "@/components/charts/time-nav";
import { EmptyState } from "@/components/page";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { UserAvatar } from "@/components/user-avatar";
import { useTimeWindow } from "@/hooks/use-time-window";
import {
  type GroupMemberInfo,
  getGroupHeartRates,
  getGroupMinuteStats,
} from "@/lib/groups-api";
import { cn } from "@/lib/utils";
import type { LatestHeartRate } from "@/lib/ws";
import { useZones } from "@/lib/zones";

/** Distinct, dark-background-friendly series colours. */
export const MEMBER_COLORS = [
  "#fb7185",
  "#60a5fa",
  "#34d399",
  "#fbbf24",
  "#a78bfa",
  "#f472b6",
  "#22d3ee",
  "#fb923c",
  "#a3e635",
  "#818cf8",
];

const BUCKET_SIZE = 5;

/** Members drawn in the chart: those sharing, plus oneself. */
export function chartMembers(
  members: GroupMemberInfo[],
  currentUserId: string,
) {
  return members.filter((m) => m.sharing || m.user_id === currentUserId);
}

/**
 * Colour per member, by position among all active members (join order).
 * Non-sharing members get a slot too, so toggling someone's sharing never
 * shifts the colours of the members after them.
 */
export function memberColors(members: GroupMemberInfo[]) {
  const map = new Map<string, string>();
  members.forEach((m, i) => {
    map.set(m.user_id, MEMBER_COLORS[i % MEMBER_COLORS.length]);
  });
  return map;
}

export function useMemberColors(members: GroupMemberInfo[]) {
  return useMemo(() => memberColors(members), [members]);
}

export function GroupHeartRateChart({
  groupId,
  members,
  currentUserId,
  liveHrData,
  wsReconnectCount,
  highlighted,
  onHighlight,
}: {
  groupId: string;
  members: GroupMemberInfo[];
  currentUserId: string;
  liveHrData: Map<string, LatestHeartRate>;
  wsReconnectCount: number;
  /** Member whose line is emphasised (others dimmed); shared with the tiles. */
  highlighted: string | null;
  onHighlight: (userId: string | null) => void;
}) {
  const latestRecordedAt = useMemo(() => {
    let max = 0;
    for (const hr of liveHrData.values()) max = Math.max(max, hr.recorded_at);
    return max || undefined;
  }, [liveHrData]);
  const timeWindow = useTimeWindow(latestRecordedAt);
  const { range, setRange, windowEnd, isLive, isRealtime, start, end } =
    timeWindow;
  const { containerProps: chartNavProps, panRef: chartPanRef } =
    useChartNav(timeWindow);
  const [axisMode, setAxisMode] = useState<AxisMode>("auto");
  const [hidden, setHidden] = useState<Set<string>>(() => new Set());
  const useMinuteStats = range.seconds >= 10800;
  const windowKey = windowEnd ?? "live";
  const queryClient = useQueryClient();

  const visibleMembers = useMemo(
    () => chartMembers(members, currentUserId),
    [members, currentUserId],
  );
  const memberColors = useMemberColors(members);

  const {
    data: rawResult,
    isPending: isPendingRaw,
    isPlaceholderData: isPlaceholderRaw,
  } = useQuery({
    queryKey: ["group-heart-rates", groupId, range.label, windowKey],
    queryFn: () =>
      getGroupHeartRates(groupId, range.label, windowEnd ?? undefined),
    enabled: !useMinuteStats,
    placeholderData: keepWindowData(groupId),
    ...(isLive
      ? {
          refetchInterval: isRealtime ? false : 60_000,
          refetchOnMount: isRealtime ? "always" : true,
          refetchOnWindowFocus: isRealtime ? "always" : true,
          refetchOnReconnect: isRealtime ? "always" : true,
          staleTime: isRealtime ? Infinity : undefined,
        }
      : PAST_QUERY),
  });

  const {
    data: minuteRecords,
    isPending: isPendingMinute,
    isPlaceholderData: isPlaceholderMinute,
  } = useQuery({
    queryKey: ["group-minute-stats", groupId, range.label, windowKey],
    queryFn: () =>
      getGroupMinuteStats(groupId, range.label, windowEnd ?? undefined),
    enabled: useMinuteStats,
    placeholderData: keepWindowData(groupId),
    ...(isLive
      ? {
          refetchInterval: 60_000,
          refetchOnMount: true,
          refetchOnWindowFocus: true,
          refetchOnReconnect: true,
        }
      : PAST_QUERY),
  });

  const isPending = useMinuteStats ? isPendingMinute : isPendingRaw;
  const isPlaceholder = useMinuteStats ? isPlaceholderMinute : isPlaceholderRaw;

  // Refetch on WS reconnect
  const prevReconnectCount = useRef(wsReconnectCount);
  useEffect(() => {
    if (wsReconnectCount !== prevReconnectCount.current) {
      prevReconnectCount.current = wsReconnectCount;
      if (isRealtime) {
        queryClient.invalidateQueries({
          queryKey: ["group-heart-rates", groupId, range.label, "live"],
        });
      }
    }
  }, [wsReconnectCount, isRealtime, queryClient, groupId, range.label]);

  // Per-user WS buffer for realtime mode
  const [wsBuffer, setWsBuffer] = useState<
    Map<string, Array<{ timestamp: number; bpm: number }>>
  >(new Map());

  // Not topped up while looking at the past: refetch the live entry on return.
  const wasLive = useRef(isLive);
  useEffect(() => {
    if (isLive && !wasLive.current) {
      setWsBuffer(new Map());
      invalidateLiveWindows(
        queryClient,
        ["group-heart-rates", "group-minute-stats"],
        groupId,
      );
    }
    wasLive.current = isLive;
  }, [isLive, queryClient, groupId]);

  // biome-ignore lint/correctness/useExhaustiveDependencies: 期間・表示対象が変わったら WS バッファを捨てる (依存はトリガーとして意図的)
  useEffect(() => {
    setWsBuffer(new Map());
  }, [range.label, groupId]);

  useEffect(() => {
    if (!isRealtime) return;
    const cutoff = Date.now() / 1000 - range.seconds;

    setWsBuffer((prev) => {
      let changed = false;
      const next = new Map(prev);

      for (const [userId, hr] of liveHrData) {
        const existing = next.get(userId) ?? [];
        if (
          existing.length > 0 &&
          existing[existing.length - 1].timestamp === hr.recorded_at
        ) {
          continue;
        }
        changed = true;
        const updated = [
          ...existing,
          { timestamp: hr.recorded_at, bpm: hr.bpm },
        ];
        const firstValid = updated.findIndex((p) => p.timestamp >= cutoff);
        next.set(userId, firstValid > 0 ? updated.slice(firstValid) : updated);
      }

      return changed ? next : prev;
    });
  }, [liveHrData, isRealtime, range.seconds]);

  const formatTimestamp = useMemo(
    () => makeTimeFormatter(range.seconds),
    [range.seconds],
  );

  // Build chart data: bucket-based for raw, per-user lines for minute-stats
  const chartData = useMemo(() => {
    if (useMinuteStats) {
      const bucketMap = new Map<number, Record<string, unknown>>();
      for (const r of minuteRecords ?? []) {
        const ts = r.timestamp * 1000;
        if (!bucketMap.has(ts)) bucketMap.set(ts, { timestamp: ts });
        bucketMap.get(ts)![r.user_id] = Math.round(r.avg_bpm * 10) / 10;
      }
      return [...bucketMap.values()].sort(
        (a, b) => (a.timestamp as number) - (b.timestamp as number),
      );
    }

    // Raw mode: 5-second buckets, merge API + WS. Rounding can push the edge
    // buckets up to 2 s outside the window, where `allowDataOverflow` would
    // clip them, so pin them to the window's ends.
    const bucketOf = (ts: number) =>
      Math.min(
        Math.max(Math.round(ts / BUCKET_SIZE) * BUCKET_SIZE, start),
        end,
      );
    const bucketMap = new Map<number, Record<string, unknown>>();

    const apiTimestamps = new Set<string>();
    for (const r of rawResult?.records ?? []) {
      if (r.timestamp < start || r.timestamp > end) continue;
      const bucket = bucketOf(r.timestamp);
      apiTimestamps.add(`${r.user_id}:${r.timestamp}`);
      if (!bucketMap.has(bucket)) bucketMap.set(bucket, { _ts: bucket });
      bucketMap.get(bucket)![r.user_id] = r.bpm;
    }

    for (const [userId, points] of isRealtime ? wsBuffer : []) {
      for (const p of points) {
        if (p.timestamp < start || p.timestamp > end) continue;
        if (apiTimestamps.has(`${userId}:${p.timestamp}`)) continue;
        const bucket = bucketOf(p.timestamp);
        if (!bucketMap.has(bucket)) bucketMap.set(bucket, { _ts: bucket });
        bucketMap.get(bucket)![userId] = p.bpm;
      }
    }

    return [...bucketMap.values()]
      .sort((a, b) => (a._ts as number) - (b._ts as number))
      .map((row) => ({ ...row, timestamp: (row._ts as number) * 1000 }));
  }, [
    rawResult,
    wsBuffer,
    minuteRecords,
    isRealtime,
    start,
    end,
    useMinuteStats,
  ]);

  const startMs = start * 1000;
  const endMs = end * 1000;
  const xTicks = useMemo(
    () => computeWindowTicks(startMs, endMs),
    [startMs, endMs],
  );

  const shownMembers = visibleMembers.filter((m) => !hidden.has(m.user_id));

  const zones = useZones();
  const yDomain = useMemo(() => {
    const values: number[] = [];
    for (const row of chartData as Record<string, unknown>[]) {
      for (const m of visibleMembers) {
        if (hidden.has(m.user_id)) continue;
        const v = row[m.user_id];
        if (typeof v === "number") values.push(v);
      }
    }
    return computeYDomain(values, axisMode);
  }, [chartData, axisMode, visibleMembers, hidden]);

  const toggleHidden = (userId: string) =>
    setHidden((prev) => {
      const next = new Set(prev);
      if (next.has(userId)) next.delete(userId);
      else next.add(userId);
      return next;
    });

  return (
    <Card>
      <CardHeader className="items-center">
        <div>
          <CardTitle>ライブ比較</CardTitle>
          <p className="mt-0.5 text-xs text-muted-foreground">
            {useMinuteStats ? "1 分ごとの平均" : "生データ"}
            {" · "}
            {!isLive
              ? "過去の表示"
              : isRealtime
                ? "リアルタイム更新"
                : "1 分ごとに更新"}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <AxisModeToggle value={axisMode} onChange={setAxisMode} />
          <RangeSelect value={range} onChange={setRange} />
        </div>
        <TimeNav window={timeWindow} className="basis-full" />
      </CardHeader>

      <CardContent className="px-2 pt-4 pb-3 sm:px-4">
        {/* Member legend: click to emphasise, eye to hide. */}
        {visibleMembers.length > 0 && (
          // biome-ignore lint/a11y/useSemanticElements: チップ群のラッパー。fieldset は既定スタイル (枠線・min-width) が flex レイアウトと干渉する
          <div
            className="mb-3 flex flex-wrap gap-1.5 px-2 sm:px-0"
            role="group"
            aria-label="表示するメンバー"
          >
            {visibleMembers.map((m) => {
              const color = memberColors.get(m.user_id) ?? "#a1a1aa";
              const isHidden = hidden.has(m.user_id);
              const isHighlighted = highlighted === m.user_id;
              return (
                <div
                  key={m.user_id}
                  className={cn(
                    "inline-flex items-center rounded-full border text-xs transition-colors",
                    isHighlighted
                      ? "border-white/25 bg-white/10"
                      : "bg-white/[0.02]",
                    isHidden && "opacity-50",
                  )}
                >
                  <button
                    type="button"
                    onClick={() =>
                      onHighlight(isHighlighted ? null : m.user_id)
                    }
                    aria-pressed={isHighlighted}
                    disabled={isHidden}
                    title="クリックで強調表示"
                    className="inline-flex items-center gap-1.5 rounded-l-full py-1 pr-1.5 pl-1 outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    <UserAvatar
                      src={m.avatar_url}
                      name={m.display_name}
                      size="xs"
                    />
                    <span
                      className="size-2 rounded-full"
                      style={{ backgroundColor: color }}
                      aria-hidden="true"
                    />
                    <span
                      className={cn(
                        "max-w-[8rem] truncate",
                        isHidden && "line-through",
                      )}
                    >
                      {m.display_name}
                    </span>
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      if (!isHidden && isHighlighted) onHighlight(null);
                      toggleHidden(m.user_id);
                    }}
                    aria-label={
                      isHidden
                        ? `${m.display_name} を表示`
                        : `${m.display_name} を非表示`
                    }
                    className="rounded-r-full py-1 pr-2 pl-1 text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    {isHidden ? (
                      <EyeOff className="size-3.5" />
                    ) : (
                      <Eye className="size-3.5" />
                    )}
                  </button>
                </div>
              );
            })}
          </div>
        )}

        {!useMinuteStats && rawResult?.truncated && (
          <p className="mb-2 px-2 text-xs text-amber-300" role="status">
            データ量が上限に達したため、期間の古い側の一部を省略して表示しています。
          </p>
        )}

        <div {...chartNavProps} aria-busy={isPlaceholder}>
          {isPlaceholder && <ChartLoadingBadge />}
          <div ref={chartPanRef}>
            {isPending || (isPlaceholder && chartData.length === 0) ? (
              <ChartSkeleton />
            ) : chartData.length === 0 ? (
              <EmptyState
                icon={<Activity />}
                title={
                  isLive
                    ? `過去 ${range.label} の心拍データはありません`
                    : "この時間帯の心拍データはありません"
                }
                description={
                  isLive
                    ? "共有中のメンバーのデータが届くと、ここに表示されます。"
                    : "← / → またはドラッグで表示する時間を移動できます。"
                }
                className="h-[300px]"
              />
            ) : (
              <ResponsiveContainer
                width="100%"
                height={300}
                className={cn(
                  "transition-opacity",
                  isPlaceholder && "opacity-50",
                )}
              >
                <LineChart
                  data={chartData as Record<string, unknown>[]}
                  margin={{ top: 8, right: 8, bottom: 0, left: -12 }}
                >
                  <CartesianGrid {...GRID_PROPS} />
                  {renderZoneBands(yDomain, zones)}
                  <XAxis
                    dataKey="timestamp"
                    type="number"
                    domain={[startMs, endMs]}
                    allowDataOverflow
                    ticks={xTicks}
                    tickFormatter={formatTimestamp}
                    {...AXIS_PROPS}
                    minTickGap={24}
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
                    content={({ active, payload, label }) => {
                      if (!active || !payload?.length) return null;
                      const rows = payload
                        .filter((p) => typeof p.value === "number")
                        .sort(
                          (a, b) => (b.value as number) - (a.value as number),
                        );
                      return (
                        <TooltipCard title={formatTimestamp(label as number)}>
                          {rows.map((p) => (
                            <TooltipRow
                              key={String(p.dataKey)}
                              color={p.color}
                              label={p.name}
                              value={`${p.value} BPM`}
                              strong={highlighted === p.dataKey}
                            />
                          ))}
                        </TooltipCard>
                      );
                    }}
                  />
                  {shownMembers.map((m) => {
                    const dim =
                      highlighted !== null && highlighted !== m.user_id;
                    return (
                      <Line
                        key={m.user_id}
                        type="monotone"
                        dataKey={m.user_id}
                        name={m.display_name}
                        stroke={memberColors.get(m.user_id) ?? "#a1a1aa"}
                        strokeWidth={highlighted === m.user_id ? 2.75 : 1.75}
                        strokeOpacity={dim ? 0.18 : 1}
                        dot={false}
                        activeDot={dim ? false : { r: 3.5, strokeWidth: 0 }}
                        isAnimationActive={false}
                        connectNulls={false}
                      />
                    );
                  })}
                </LineChart>
              </ResponsiveContainer>
            )}
          </div>
        </div>
      </CardContent>
    </Card>
  );
}
