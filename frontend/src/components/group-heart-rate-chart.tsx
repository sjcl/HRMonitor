import { useState, useEffect, useRef, useMemo } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Activity, Eye, EyeOff } from "lucide-react";
import {
  LineChart,
  Line,
  XAxis,
  YAxis,
  CartesianGrid,
  Tooltip,
  ResponsiveContainer,
} from "recharts";
import {
  getGroupHeartRates,
  getGroupMinuteStats,
  type GroupMemberInfo,
} from "@/lib/groups-api";
import { type LatestHeartRate } from "@/lib/ws";
import { cn } from "@/lib/utils";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { UserAvatar } from "@/components/user-avatar";
import { EmptyState } from "@/components/page";
import {
  AXIS_PROPS,
  AxisModeToggle,
  ChartSkeleton,
  GRID_PROPS,
  PRESETS,
  RangeSelect,
  TooltipCard,
  TooltipRow,
  computeTicks,
  computeYDomain,
  makeTimeFormatter,
  renderZoneBands,
  type AxisMode,
  type Preset,
} from "@/components/charts/chart-kit";

/** Distinct, dark-background-friendly series colours. */
export const MEMBER_COLORS = [
  "#fb7185", "#60a5fa", "#34d399", "#fbbf24", "#a78bfa",
  "#f472b6", "#22d3ee", "#fb923c", "#a3e635", "#818cf8",
];

const BUCKET_SIZE = 5;

/** Members drawn in the chart: those sharing, plus oneself. */
export function chartMembers(members: GroupMemberInfo[], currentUserId: string) {
  return members.filter((m) => m.sharing || m.user_id === currentUserId);
}

/** Stable colour per member, by position among the charted members. */
export function useMemberColors(members: GroupMemberInfo[], currentUserId: string) {
  return useMemo(() => {
    const map = new Map<string, string>();
    chartMembers(members, currentUserId).forEach((m, i) => {
      map.set(m.user_id, MEMBER_COLORS[i % MEMBER_COLORS.length]);
    });
    return map;
  }, [members, currentUserId]);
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
  const [range, setRange] = useState<Preset>(PRESETS[2]);
  const [axisMode, setAxisMode] = useState<AxisMode>("auto");
  const [hidden, setHidden] = useState<Set<string>>(() => new Set());
  const isRealtime = range.seconds <= 3600;
  const useMinuteStats = range.seconds >= 10800;
  const queryClient = useQueryClient();

  const visibleMembers = useMemo(() => chartMembers(members, currentUserId), [members, currentUserId]);
  const memberColors = useMemberColors(members, currentUserId);

  const { data: rawResult, isPending: isPendingRaw } = useQuery({
    queryKey: ["group-heart-rates", groupId, range.label],
    queryFn: () => getGroupHeartRates(groupId, range.label),
    enabled: !useMinuteStats,
    refetchInterval: isRealtime ? false : 60_000,
    refetchOnMount: isRealtime ? "always" : true,
    refetchOnWindowFocus: isRealtime ? "always" : true,
    refetchOnReconnect: isRealtime ? "always" : true,
    staleTime: isRealtime ? Infinity : undefined,
  });

  const { data: minuteRecords, isPending: isPendingMinute } = useQuery({
    queryKey: ["group-minute-stats", groupId, range.label],
    queryFn: () => getGroupMinuteStats(groupId, range.label),
    enabled: useMinuteStats,
    refetchInterval: 60_000,
    refetchOnMount: true,
    refetchOnWindowFocus: true,
    refetchOnReconnect: true,
  });

  const isPending = useMinuteStats ? isPendingMinute : isPendingRaw;

  // Refetch on WS reconnect
  const prevReconnectCount = useRef(wsReconnectCount);
  useEffect(() => {
    if (wsReconnectCount !== prevReconnectCount.current) {
      prevReconnectCount.current = wsReconnectCount;
      if (isRealtime) {
        queryClient.invalidateQueries({ queryKey: ["group-heart-rates", groupId, range.label] });
      }
    }
  }, [wsReconnectCount, isRealtime, queryClient, groupId, range.label]);

  // Per-user WS buffer for realtime mode
  const [wsBuffer, setWsBuffer] = useState<Map<string, Array<{ timestamp: number; bpm: number }>>>(
    new Map(),
  );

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
        if (existing.length > 0 && existing[existing.length - 1].timestamp === hr.recorded_at) {
          continue;
        }
        changed = true;
        const updated = [...existing, { timestamp: hr.recorded_at, bpm: hr.bpm }];
        const firstValid = updated.findIndex((p) => p.timestamp >= cutoff);
        next.set(userId, firstValid > 0 ? updated.slice(firstValid) : updated);
      }

      return changed ? next : prev;
    });
  }, [liveHrData, isRealtime, range.seconds]);

  const formatTimestamp = useMemo(() => makeTimeFormatter(range.seconds), [range.seconds]);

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

    // Raw mode: 5-second buckets, merge API + WS
    const now = Date.now() / 1000;
    const cutoff = isRealtime ? now - range.seconds : 0;
    const bucketMap = new Map<number, Record<string, unknown>>();

    const apiTimestamps = new Set<string>();
    for (const r of rawResult?.records ?? []) {
      if (r.timestamp < cutoff) continue;
      const bucket = Math.round(r.timestamp / BUCKET_SIZE) * BUCKET_SIZE;
      apiTimestamps.add(`${r.user_id}:${r.timestamp}`);
      if (!bucketMap.has(bucket)) bucketMap.set(bucket, { _ts: bucket });
      bucketMap.get(bucket)![r.user_id] = r.bpm;
    }

    for (const [userId, points] of wsBuffer) {
      for (const p of points) {
        if (p.timestamp < cutoff) continue;
        if (apiTimestamps.has(`${userId}:${p.timestamp}`)) continue;
        const bucket = Math.round(p.timestamp / BUCKET_SIZE) * BUCKET_SIZE;
        if (!bucketMap.has(bucket)) bucketMap.set(bucket, { _ts: bucket });
        bucketMap.get(bucket)![userId] = p.bpm;
      }
    }

    return [...bucketMap.values()]
      .sort((a, b) => (a._ts as number) - (b._ts as number))
      .map((row) => ({ ...row, timestamp: (row._ts as number) * 1000 }));
  }, [rawResult, wsBuffer, minuteRecords, isRealtime, range.seconds, useMinuteStats]);

  const xTicks = useMemo(() => computeTicks(chartData as Array<{ timestamp: number }>), [chartData]);

  const shownMembers = visibleMembers.filter((m) => !hidden.has(m.user_id));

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
            {useMinuteStats ? "1 分ごとの平均" : isRealtime ? "リアルタイム更新" : "1 分ごとに更新"}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <AxisModeToggle value={axisMode} onChange={setAxisMode} />
          <RangeSelect value={range} onChange={setRange} />
        </div>
      </CardHeader>

      <CardContent className="px-2 pt-4 pb-3 sm:px-4">
        {/* Member legend: click to emphasise, eye to hide. */}
        {visibleMembers.length > 0 && (
          <div className="mb-3 flex flex-wrap gap-1.5 px-2 sm:px-0" role="group" aria-label="表示するメンバー">
            {visibleMembers.map((m) => {
              const color = memberColors.get(m.user_id) ?? "#a1a1aa";
              const isHidden = hidden.has(m.user_id);
              const isHighlighted = highlighted === m.user_id;
              return (
                <div
                  key={m.user_id}
                  className={cn(
                    "inline-flex items-center rounded-full border text-xs transition-colors",
                    isHighlighted ? "border-white/25 bg-white/10" : "bg-white/[0.02]",
                    isHidden && "opacity-50",
                  )}
                >
                  <button
                    type="button"
                    onClick={() => onHighlight(isHighlighted ? null : m.user_id)}
                    aria-pressed={isHighlighted}
                    disabled={isHidden}
                    title="クリックで強調表示"
                    className="inline-flex items-center gap-1.5 rounded-l-full py-1 pr-1.5 pl-1 outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    <UserAvatar src={m.avatar_url} name={m.display_name} size="xs" />
                    <span className="size-2 rounded-full" style={{ backgroundColor: color }} aria-hidden="true" />
                    <span className={cn("max-w-[8rem] truncate", isHidden && "line-through")}>
                      {m.display_name}
                    </span>
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      if (!isHidden && isHighlighted) onHighlight(null);
                      toggleHidden(m.user_id);
                    }}
                    aria-label={isHidden ? `${m.display_name} を表示` : `${m.display_name} を非表示`}
                    className="rounded-r-full py-1 pr-2 pl-1 text-muted-foreground outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    {isHidden ? <EyeOff className="size-3.5" /> : <Eye className="size-3.5" />}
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

        {isPending ? (
          <ChartSkeleton />
        ) : chartData.length === 0 ? (
          <EmptyState
            icon={<Activity />}
            title={`過去 ${range.label} の心拍データはありません`}
            description="共有中のメンバーのデータが届くと、ここに表示されます。"
            className="h-[300px]"
          />
        ) : (
          <ResponsiveContainer width="100%" height={300}>
            <LineChart data={chartData as Record<string, unknown>[]} margin={{ top: 8, right: 8, bottom: 0, left: -12 }}>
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
                content={({ active, payload, label }) => {
                  if (!active || !payload?.length) return null;
                  const rows = payload
                    .filter((p) => typeof p.value === "number")
                    .sort((a, b) => (b.value as number) - (a.value as number));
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
                const dim = highlighted !== null && highlighted !== m.user_id;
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
      </CardContent>
    </Card>
  );
}
