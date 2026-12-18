import { useMutation } from "@tanstack/react-query";
import { ArrowRight, KeyRound, Loader2, Radio } from "lucide-react";
import { Link } from "react-router";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { createPulsoidConnect } from "@/lib/api";

/**
 * Shown on the user's own page while no data source is configured: neither a
 * Pulsoid connection nor an active ingest token, and no reading has arrived.
 */
export function SetupCard() {
  const connect = useMutation({
    mutationFn: () => createPulsoidConnect("/settings"),
    onSuccess: (data) => {
      window.location.href = `/api/oauth/pulsoid/connect/${data.request_id}`;
    },
  });

  return (
    <Card className="overflow-hidden border-rose-400/20 bg-gradient-to-br from-rose-500/[0.07] via-card to-card">
      <div className="p-5 sm:p-6">
        <h2 className="text-base font-semibold">
          心拍データの送信元を設定しましょう
        </h2>
        <p className="mt-1 text-sm text-muted-foreground">
          どちらか一方を設定すると、ここにリアルタイムの心拍数と波形が表示されます。
        </p>
        <div className="mt-5 grid gap-3 md:grid-cols-2">
          <div className="flex flex-col rounded-xl border bg-white/[0.02] p-4">
            <div className="flex items-center gap-3">
              <span className="flex size-9 items-center justify-center rounded-lg bg-emerald-400/10 text-emerald-300 ring-1 ring-emerald-400/20">
                <Radio className="size-4" aria-hidden="true" />
              </span>
              <div>
                <p className="font-medium">Pulsoid を連携</p>
                <p className="text-xs text-muted-foreground">
                  おすすめ・数クリックで完了
                </p>
              </div>
            </div>
            <p className="mt-3 flex-1 text-sm text-muted-foreground">
              Pulsoid アプリで計測中の心拍数を自動で受信します。
            </p>
            {connect.error && (
              <p className="mt-2 text-sm text-red-400">
                {connect.error.message}
              </p>
            )}
            <Button
              variant="brand"
              className="mt-4 self-start"
              onClick={() => connect.mutate()}
              disabled={connect.isPending}
            >
              {connect.isPending && (
                <Loader2 className="animate-spin" aria-hidden="true" />
              )}
              Pulsoid と連携する
            </Button>
          </div>
          <div className="flex flex-col rounded-xl border bg-white/[0.02] p-4">
            <div className="flex items-center gap-3">
              <span className="flex size-9 items-center justify-center rounded-lg bg-sky-400/10 text-sky-300 ring-1 ring-sky-400/20">
                <KeyRound className="size-4" aria-hidden="true" />
              </span>
              <div>
                <p className="font-medium">自前クライアント用トークンを作成</p>
                <p className="text-xs text-muted-foreground">
                  開発者向け・HTTP API
                </p>
              </div>
            </div>
            <p className="mt-3 flex-1 text-sm text-muted-foreground">
              独自のアプリやデバイスから HTTP で心拍数を送信します。
            </p>
            <Button variant="outline" className="mt-4 self-start" asChild>
              <Link to="/settings#ingest-tokens">
                トークンを作成
                <ArrowRight aria-hidden="true" />
              </Link>
            </Button>
          </div>
        </div>
      </div>
    </Card>
  );
}
