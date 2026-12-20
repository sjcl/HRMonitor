import { useQuery } from "@tanstack/react-query";
import { Heart } from "lucide-react";
import { Card } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { UserAvatar } from "@/components/user-avatar";
import { WsStatusBadge } from "@/components/ws-status-badge";
import { useNow } from "@/hooks/use-now";
import { getDailyStats } from "@/lib/api";
import { formatClock, todayInTz } from "@/lib/dates";
import { formatStaleAge, isStale } from "@/lib/freshness";
import { cn } from "@/lib/utils";
import type { LatestHeartRate, WsStatus } from "@/lib/ws";
import { useZones, zoneFor } from "@/lib/zones";

interface Profile {
  display_name: string;
  avatar_url: string | null;
  timezone: string;
}

/**
 * First-view card: who, the current BPM with its zone, and today's
 * min / avg / max. Owns its `useNow` tick so the 10 s freshness refresh
 * re-renders only this card, not the charts below it.
 */
export function LiveHeroCard({
  userId,
  profile,
  latestHr,
  wsStatus,
}: {
  userId: string;
  profile: Profile;
  latestHr: LatestHeartRate | null | undefined;
  wsStatus: WsStatus;
}) {
  const now = useNow();
  const tz = profile.timezone;
  const today = todayInTz(tz);

  // Same key as DailyStats' "today", so the two share one request.
  const { data: todayStats, isPending: statsPending } = useQuery({
    queryKey: ["daily-stats", userId, tz, today],
    queryFn: () => getDailyStats(userId, today),
    refetchInterval: 60_000,
    refetchOnWindowFocus: false,
  });

  const stale = latestHr ? isStale(latestHr.recorded_at, now) : true;
  const zones = useZones();
  const zone = latestHr ? zoneFor(latestHr.bpm, zones) : null;
  const live = !!latestHr && !stale;

  return (
    <Card className="relative overflow-hidden">
      {/* Zone-tinted glow behind the number; fades out when stale. */}
      <div
        aria-hidden="true"
        className="pointer-events-none absolute -top-24 -left-16 size-72 rounded-full blur-3xl transition-[background-color,opacity] duration-700"
        style={{
          backgroundColor: zone?.color ?? "#71717a",
          opacity: live ? 0.13 : 0.04,
        }}
      />
      <div className="relative grid gap-6 p-5 sm:p-6 lg:grid-cols-[1fr_auto] lg:items-end">
        <div className="lg:col-span-2">
          <div className="flex items-center gap-3">
            <UserAvatar
              src={profile.avatar_url}
              name={profile.display_name}
              size="lg"
            />
            <div className="min-w-0 flex-1">
              <h1 className="truncate text-lg font-semibold tracking-tight">
                {profile.display_name}
              </h1>
              <p className="text-xs text-muted-foreground">{tz}</p>
            </div>
            <WsStatusBadge status={wsStatus} />
          </div>
        </div>
        <div className="min-w-0">
          <div className="flex items-end gap-4">
            <Heart
              aria-hidden="true"
              className={cn(
                "mb-3 size-8 shrink-0 transition-colors sm:size-9",
                live ? "animate-heartbeat" : "",
              )}
              style={{ color: live && zone ? zone.color : "#52525b" }}
              fill="currentColor"
              fillOpacity={live ? 0.25 : 0.1}
            />
            <div className="flex items-baseline gap-2">
              <span
                data-testid="current-bpm"
                className={cn(
                  "text-7xl leading-none font-semibold tracking-tighter tabular-nums sm:text-8xl",
                  live ? "text-foreground" : "text-zinc-500",
                )}
              >
                {latestHr ? latestHr.bpm : "—"}
              </span>
              <span className="text-lg font-medium text-muted-foreground">
                BPM
              </span>
            </div>
          </div>

          <div className="mt-4 flex flex-wrap items-center gap-2 text-sm">
            {zone && (
              <span
                className={cn(
                  "inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-xs font-medium",
                  stale
                    ? "border-white/10 bg-white/5 text-zinc-400"
                    : [zone.soft, zone.text],
                )}
              >
                <span
                  aria-hidden="true"
                  className="size-1.5 rounded-full"
                  style={{ backgroundColor: stale ? "#71717a" : zone.color }}
                />
                {zone.label}ゾーン
              </span>
            )}
            <span className="text-muted-foreground tabular-nums">
              {latestHr
                ? stale
                  ? formatStaleAge(latestHr.recorded_at, now, tz)
                  : formatClock(latestHr.recorded_at, tz)
                : "まだ計測データがありません"}
            </span>
          </div>

          <ZoneScale bpm={latestHr && !stale ? latestHr.bpm : null} />
        </div>

        <dl className="grid grid-cols-3 gap-2 sm:gap-3 lg:w-80">
          <TodayStat
            label="今日の最小"
            value={todayStats?.min_bpm}
            pending={statsPending}
          />
          <TodayStat
            label="今日の平均"
            value={todayStats ? Math.round(todayStats.avg_bpm) : undefined}
            pending={statsPending}
          />
          <TodayStat
            label="今日の最大"
            value={todayStats?.max_bpm}
            pending={statsPending}
          />
        </dl>
      </div>
    </Card>
  );
}

function TodayStat({
  label,
  value,
  pending,
}: {
  label: string;
  value: number | undefined;
  pending: boolean;
}) {
  const zones = useZones();
  const zone = value !== undefined ? zoneFor(value, zones) : null;
  return (
    <div className="rounded-lg border bg-white/[0.02] px-3 py-2.5">
      <dt className="text-[11px] text-muted-foreground">{label}</dt>
      <dd className="mt-1 flex items-baseline gap-1">
        {pending ? (
          <Skeleton className="h-7 w-12" />
        ) : (
          <>
            <span
              className={cn(
                "text-2xl font-semibold tabular-nums",
                zone?.text ?? "text-zinc-500",
              )}
            >
              {value ?? "—"}
            </span>
            <span className="text-[11px] text-subtle-foreground">BPM</span>
          </>
        )}
      </dd>
    </div>
  );
}

/** Four-segment zone bar with a marker at the current reading. */
function ZoneScale({ bpm }: { bpm: number | null }) {
  const zones = useZones();
  // Widen the default 40–190 view when a boundary sits outside it, so every
  // segment stays visible.
  const lo = Math.min(40, zones[1].min - 10);
  const hi = Math.max(190, zones[3].min + 10);
  const pos =
    bpm === null ? null : Math.min(1, Math.max(0, (bpm - lo) / (hi - lo)));
  return (
    <div className="mt-5 max-w-md" aria-hidden="true">
      <div className="relative flex h-1.5 gap-0.5">
        {zones.map((z) => {
          const from = Math.max(z.min, lo);
          const to = Math.min(z.max, hi);
          return (
            <div
              key={z.id}
              className="h-full rounded-full"
              style={{
                flexGrow: to - from,
                backgroundColor: z.color,
                opacity: 0.35,
              }}
            />
          );
        })}
        {pos !== null && (
          <div
            className="absolute top-1/2 size-3 -translate-x-1/2 -translate-y-1/2 rounded-full border-2 border-background bg-white shadow transition-[left] duration-500"
            style={{ left: `${pos * 100}%` }}
          />
        )}
      </div>
      <div className="mt-1.5 flex text-[10px] text-subtle-foreground">
        {zones.map((z) => {
          const from = Math.max(z.min, lo);
          const to = Math.min(z.max, hi);
          return (
            <span key={z.id} style={{ flexGrow: to - from, flexBasis: 0 }}>
              {z.label}
            </span>
          );
        })}
      </div>
    </div>
  );
}

export function LiveHeroSkeleton() {
  return (
    <Card className="p-5 sm:p-6" role="status" aria-label="読み込み中">
      <div className="flex items-center gap-3">
        <Skeleton className="size-10 rounded-full" />
        <div className="space-y-1.5">
          <Skeleton className="h-4 w-32" />
          <Skeleton className="h-3 w-20" />
        </div>
      </div>
      <Skeleton className="mt-6 h-20 w-56" />
      <Skeleton className="mt-4 h-4 w-40" />
    </Card>
  );
}
