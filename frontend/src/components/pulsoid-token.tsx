import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  CheckCircle2,
  CircleAlert,
  Info,
  Loader2,
  Radio,
  Unplug,
} from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Skeleton } from "@/components/ui/skeleton";
import {
  createPulsoidConnect,
  deletePulsoidToken,
  getPulsoidToken,
  setManualPulsoidToken,
} from "@/lib/api";
import { cn } from "@/lib/utils";

const RESULT_MESSAGES: Record<
  string,
  { text: string; tone: "info" | "warning" | "error" }
> = {
  authorized: {
    text: "Pulsoid の認可が完了しました。通常は数秒で接続されます（最大 1 分ほどかかる場合があります）。",
    tone: "info",
  },
  denied: { text: "Pulsoid の認可がキャンセルされました。", tone: "warning" },
  exchange_failed: {
    text: "接続に失敗しました。もう一度お試しください。",
    tone: "error",
  },
  invalid_state: {
    text: "セキュリティ確認に失敗しました。もう一度お試しください。",
    tone: "error",
  },
};

function Notice({
  tone,
  children,
}: {
  tone: "info" | "warning" | "error";
  children: ReactNode;
}) {
  const Icon = tone === "error" ? CircleAlert : Info;
  return (
    <p
      className={cn(
        "flex items-start gap-2 rounded-lg border px-3 py-2 text-sm",
        tone === "info" && "border-sky-400/20 bg-sky-400/[0.06] text-sky-200",
        tone === "warning" &&
          "border-amber-400/20 bg-amber-400/[0.06] text-amber-200",
        tone === "error" && "border-red-400/20 bg-red-400/[0.06] text-red-300",
      )}
    >
      <Icon className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
      <span>{children}</span>
    </p>
  );
}

export function PulsoidToken({ oauthResult }: { oauthResult?: string | null }) {
  const queryClient = useQueryClient();
  const confirm = useConfirm();
  const [manualToken, setManualToken] = useState("");
  const [pendingWarning, setPendingWarning] = useState<string | null>(null);
  const warningTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Clear the query param from URL after displaying
  useEffect(() => {
    if (oauthResult) {
      window.history.replaceState({}, "", "/settings");
    }
  }, [oauthResult]);

  const { data: token, isLoading } = useQuery({
    queryKey: ["pulsoid-token"],
    queryFn: () => getPulsoidToken(),
    refetchOnWindowFocus: false,
    refetchInterval: (query) => {
      const data = query.state.data;
      if (data && data.connection_state === "pending") return 2000;
      return false;
    },
  });

  // Clear warning when token reaches a terminal state (connected or errored)
  useEffect(() => {
    if (token && token.connection_state !== "pending") {
      setPendingWarning(null);
    }
  }, [token]);

  // Cleanup timer on unmount
  useEffect(() => {
    return () => {
      if (warningTimerRef.current) clearTimeout(warningTimerRef.current);
    };
  }, []);

  const connectMutation = useMutation({
    mutationFn: () => createPulsoidConnect("/settings"),
    onSuccess: (data) => {
      window.location.href = `/api/oauth/pulsoid/connect/${data.request_id}`;
    },
  });

  const manualMutation = useMutation({
    mutationFn: (accessToken: string) => setManualPulsoidToken(accessToken),
    onSuccess: () => {
      setPendingWarning(
        "保存しました。通常は数秒で接続されます（最大 1 分ほどかかる場合があります）。",
      );
      if (warningTimerRef.current) clearTimeout(warningTimerRef.current);
      setManualToken("");
      toast.success("Pulsoid のトークンを保存しました");
      queryClient.invalidateQueries({ queryKey: ["pulsoid-token"] });
      queryClient.invalidateQueries({ queryKey: ["users"] });
    },
  });

  const disconnectMutation = useMutation({
    mutationFn: () => deletePulsoidToken(),
    onSuccess: () => {
      setPendingWarning(
        "連携を解除しました。受信は通常数秒で停止します（最大 1 分ほどかかる場合があります）。",
      );
      if (warningTimerRef.current) clearTimeout(warningTimerRef.current);
      warningTimerRef.current = setTimeout(
        () => setPendingWarning(null),
        90_000,
      );
      toast.success("Pulsoid との連携を解除しました");
      queryClient.invalidateQueries({ queryKey: ["pulsoid-token"] });
      queryClient.invalidateQueries({ queryKey: ["users"] });
    },
    onError: () => toast.error("連携を解除できませんでした"),
  });

  if (isLoading) {
    return <Skeleton className="h-24 w-full" />;
  }

  const resultMessage = oauthResult ? RESULT_MESSAGES[oauthResult] : null;
  const notices = (
    <>
      {resultMessage && (
        <Notice tone={resultMessage.tone}>{resultMessage.text}</Notice>
      )}
      {pendingWarning && <Notice tone="warning">{pendingWarning}</Notice>}
    </>
  );

  // Token not configured — show connect options
  if (token === null || token === undefined) {
    return (
      <div className="space-y-4">
        {notices}
        <div className="flex flex-col gap-3 rounded-lg border bg-white/[0.02] p-4 sm:flex-row sm:items-center sm:justify-between">
          <div className="flex items-center gap-3">
            <span className="flex size-9 shrink-0 items-center justify-center rounded-lg bg-emerald-400/10 text-emerald-300 ring-1 ring-emerald-400/20">
              <Radio className="size-4" aria-hidden="true" />
            </span>
            <div>
              <p className="text-sm font-medium">Pulsoid アカウントで連携</p>
              <p className="text-xs text-muted-foreground">
                おすすめ。トークンは自動で更新されます。
              </p>
            </div>
          </div>
          <Button
            variant="brand"
            onClick={() => connectMutation.mutate()}
            disabled={connectMutation.isPending}
          >
            {connectMutation.isPending && (
              <Loader2 className="animate-spin" aria-hidden="true" />
            )}
            Pulsoid と連携する
          </Button>
        </div>
        {connectMutation.error && (
          <p className="text-sm text-red-400">
            {connectMutation.error.message}
          </p>
        )}

        <div className="flex items-center gap-3">
          <div className="h-px flex-1 bg-border" />
          <span className="text-xs text-subtle-foreground">または</span>
          <div className="h-px flex-1 bg-border" />
        </div>

        <form
          className="grid gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            if (manualToken.trim()) manualMutation.mutate(manualToken);
          }}
        >
          <Label htmlFor="pulsoid-manual-token">
            アクセストークンを手動で入力
          </Label>
          <div className="flex gap-2">
            <Input
              id="pulsoid-manual-token"
              type="password"
              value={manualToken}
              onChange={(e) => setManualToken(e.target.value)}
              placeholder="Pulsoid のアクセストークンを貼り付け"
              autoComplete="off"
            />
            <Button
              type="submit"
              variant="secondary"
              disabled={manualMutation.isPending || !manualToken.trim()}
            >
              {manualMutation.isPending ? "保存中..." : "保存"}
            </Button>
          </div>
          {manualMutation.error && (
            <p className="text-sm text-red-400">
              {manualMutation.error.message}
            </p>
          )}
        </form>
      </div>
    );
  }

  // Token configured — show status
  const sourceLabel = token.source === "oauth" ? "OAuth" : "手動トークン";

  return (
    <div className="space-y-4">
      {notices}
      <div className="flex flex-col gap-4 rounded-lg border bg-white/[0.02] p-4 sm:flex-row sm:items-center sm:justify-between">
        <div className="min-w-0 space-y-1.5">
          <div className="flex flex-wrap items-center gap-2">
            {token.connection_state === "connected" ? (
              <Badge variant="success">
                <CheckCircle2 />
                接続中
              </Badge>
            ) : token.connection_state === "error" ? (
              <Badge variant="destructive">
                <CircleAlert />
                エラー
              </Badge>
            ) : (
              <Badge variant="warning">
                <Loader2 className="animate-spin" />
                {token.last_error ? "再接続中" : "接続処理中"}
              </Badge>
            )}
            <Badge variant="outline">{sourceLabel}</Badge>
          </div>
          <p className="text-xs break-words text-muted-foreground">
            {token.connection_state === "error"
              ? (token.last_error ?? "不明なエラー")
              : token.connection_state === "connected"
                ? token.last_connected_at
                  ? `最終接続: ${new Date(token.last_connected_at * 1000).toLocaleString("ja-JP")}`
                  : "心拍データを受信しています"
                : (token.last_error ?? "まもなく接続されます")}
          </p>
        </div>
        <Button
          variant="destructive-outline"
          size="sm"
          className="self-start sm:self-center"
          disabled={disconnectMutation.isPending}
          onClick={async () => {
            const ok = await confirm({
              title: "Pulsoid との連携を解除しますか？",
              description:
                "心拍データの受信が停止します。あとで再び連携できます。",
              confirmLabel: "解除する",
              destructive: true,
            });
            if (ok) disconnectMutation.mutate();
          }}
        >
          <Unplug aria-hidden="true" />
          連携を解除
        </Button>
      </div>
    </div>
  );
}
