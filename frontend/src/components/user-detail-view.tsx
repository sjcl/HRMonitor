import { useQuery, useQueryClient } from "@tanstack/react-query";
import { AlertTriangle, Lock, Settings } from "lucide-react";
import { Link } from "react-router";
import { DailyStats } from "@/components/daily-stats";
import { HeartRateChart } from "@/components/heart-rate-chart";
import { INGEST_TOKENS_KEY } from "@/components/ingest-tokens";
import { LiveHeroCard, LiveHeroSkeleton } from "@/components/live-hero-card";
import { EmptyState } from "@/components/page";
import { SetupCard } from "@/components/setup-card";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { useInView } from "@/hooks/use-in-view";
import { useRefreshOnReturn } from "@/hooks/use-refresh-on-return";
import {
  ApiError,
  getHeartRateProfile,
  getPulsoidToken,
  listIngestTokens,
} from "@/lib/api";
import { useCurrentUser } from "@/lib/auth";
import { useUserHeartRateWs } from "@/lib/ws";
import { ZonesProvider } from "@/lib/zones";

export function UserDetailView({ userId }: { userId: string }) {
  const {
    data: user,
    status,
    error,
  } = useQuery({
    queryKey: ["heart-rate-profile", userId],
    queryFn: () => getHeartRateProfile(userId),
    retry: false,
  });
  // Zones, name and timezone may have been changed on another device.
  useRefreshOnReturn(["heart-rate-profile", userId], () =>
    getHeartRateProfile(userId),
  );
  const { data: currentUser } = useCurrentUser();
  const isSelf = currentUser?.id === userId;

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
    onRevoked: () =>
      queryClient.invalidateQueries({
        queryKey: ["heart-rate-profile", userId],
      }),
  });

  // Data-source status, for the onboarding card on one's own page. Same keys
  // as the settings page, so the two stay in sync.
  const { data: pulsoid, isSuccess: pulsoidLoaded } = useQuery({
    queryKey: ["pulsoid-token"],
    queryFn: () => getPulsoidToken(),
    enabled: isSelf,
    refetchOnWindowFocus: false,
  });
  const {
    data: ingestTokens,
    isSuccess: tokensLoaded,
    dataUpdatedAt,
  } = useQuery({
    queryKey: INGEST_TOKENS_KEY,
    queryFn: listIngestTokens,
    enabled: isSelf,
  });
  const nowSecs = Math.floor(dataUpdatedAt / 1000);
  const hasActiveToken = (ingestTokens ?? []).some(
    (t) => t.expires_at === null || t.expires_at > nowSecs,
  );
  const needsSetup =
    isSelf &&
    pulsoidLoaded &&
    tokensLoaded &&
    pulsoid === null &&
    !hasActiveToken &&
    !latestHr;

  if (status === "error") {
    const forbidden = error instanceof ApiError && error.status === 403;
    return (
      <Card>
        <EmptyState
          icon={forbidden ? <Lock /> : <AlertTriangle />}
          tone={forbidden ? "default" : "error"}
          title={forbidden ? "非公開" : "エラー"}
          description={
            forbidden
              ? "このユーザーの心拍データは公開されていません。"
              : error instanceof Error
                ? error.message
                : "ユーザー情報を取得できませんでした。"
          }
          className="py-16"
        />
      </Card>
    );
  }

  if (!user) {
    return (
      <div className="space-y-4">
        <LiveHeroSkeleton />
        <Card className="p-5">
          <Skeleton className="h-[300px] w-full" />
        </Card>
      </div>
    );
  }

  // Colour everything by the zones of the person being viewed.
  return (
    <ZonesProvider settings={user.heart_rate_zones}>
      <div className="space-y-4">
        <LiveHeroCard
          userId={userId}
          profile={user}
          latestHr={latestHr}
          wsStatus={wsStatus}
        />

        {needsSetup && <SetupCard />}

        <HeartRateChart
          userId={userId}
          latestHr={latestHr}
          wsReconnectCount={reconnectCount}
          emptyAction={
            isSelf && !needsSetup ? (
              <Button variant="outline" size="sm" asChild>
                <Link to="/settings">
                  <Settings aria-hidden="true" />
                  データ送信元の設定
                </Link>
              </Button>
            ) : undefined
          }
        />

        <section ref={dailyStatsRef} className="min-h-[200px]">
          {dailyStatsInView && (
            <DailyStats
              userId={userId}
              timezone={user.timezone}
              key={user.timezone}
            />
          )}
        </section>
      </div>
    </ZonesProvider>
  );
}
