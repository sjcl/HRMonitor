import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ApiError, getHeartRateProfile } from "@/lib/api";
import { HeartRateChart } from "@/components/heart-rate-chart";
import { DailyStats } from "@/components/daily-stats";
import { useUserHeartRateWs, type LatestHeartRate } from "@/lib/ws";
import { WsStatusBadge } from "@/components/ws-status-badge";
import { formatStaleAge, isStale } from "@/lib/freshness";
import { useNow } from "@/hooks/use-now";
import { UserAvatar } from "@/components/user-avatar";
import { useInView } from "@/hooks/use-in-view";

export function UserDetailView({ userId }: { userId: string }) {
  const { data: user, status, error } = useQuery({
    queryKey: ["heart-rate-profile", userId],
    queryFn: () => getHeartRateProfile(userId),
    retry: false,
  });

  const { ref: dailyStatsRef, inView: dailyStatsInView } = useInView();

  // Only subscribe to WS once the user fetch has succeeded — otherwise a
  // forbidden user detail page would still trigger WS subscription.
  const authorized = status === "success";
  const queryClient = useQueryClient();
  const {
    data: latestHr,
    reconnectCount,
    status: wsStatus,
  } = useUserHeartRateWs(authorized ? userId : null, {
    // The gateway closed with 4403: refetch the profile so the 403 lands
    // and the page switches to its "非公開" view right away.
    onRevoked: () => queryClient.invalidateQueries({ queryKey: ["heart-rate-profile", userId] }),
  });

  if (status === "error") {
    const forbidden = error instanceof ApiError && error.status === 403;
    return (
      <div>
        <h1 className="text-2xl font-bold mb-4">
          {forbidden ? "非公開" : "エラー"}
        </h1>
        <p className="text-gray-400">
          {forbidden
            ? "このユーザーの心拍データは公開されていません。"
            : error instanceof Error
              ? error.message
              : "ユーザー情報を取得できませんでした。"}
        </p>
      </div>
    );
  }

  return (
    <div>
      <div className="flex items-center gap-4 mb-6">
        <UserAvatar src={user?.avatar_url} name={user?.display_name ?? ""} size="lg" />
        <h1 className="text-2xl font-bold">{user?.display_name ?? "Loading..."}</h1>
        {latestHr && <LatestReading hr={latestHr} timeZone={user?.timezone} />}
        {authorized && (
          <span className="ml-auto">
            <WsStatusBadge status={wsStatus} />
          </span>
        )}
      </div>

      {authorized && (
        <section className="mb-8">
          <h2 className="text-lg font-semibold mb-3">Heart Rate</h2>
          <HeartRateChart userId={userId} latestHr={latestHr} wsReconnectCount={reconnectCount} />
        </section>
      )}

      {user && (
        <section className="mb-8" ref={dailyStatsRef}>
          <h2 className="text-lg font-semibold mb-3">Daily Statistics</h2>
          {dailyStatsInView && (
            <DailyStats userId={userId} timezone={user.timezone} key={user.timezone} />
          )}
        </section>
      )}
    </div>
  );
}

/**
 * The header's current-BPM readout. Once the reading is
 * 30 s (`STALE_AFTER_SECS`) old it is toned down and labelled with its age, so
 * a value the sensor stopped sending a while ago is not read as live.
 */
function LatestReading({ hr, timeZone }: { hr: LatestHeartRate; timeZone?: string }) {
  const now = useNow();
  const stale = isStale(hr.recorded_at, now);
  return (
    <>
      <span
        className={`text-3xl font-mono font-bold ${stale ? "text-gray-400" : "text-red-400"}`}
      >
        {hr.bpm} BPM
      </span>
      <span className="text-sm text-gray-400">
        {stale
          ? formatStaleAge(hr.recorded_at, now, timeZone)
          : new Date(hr.recorded_at * 1000).toLocaleTimeString("ja-JP", {
              timeZone,
              hour: "2-digit",
              minute: "2-digit",
              second: "2-digit",
            })}
      </span>
    </>
  );
}
