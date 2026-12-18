import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Check, Copy, KeyRound, Loader2, Terminal, X } from "lucide-react";
import { useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { NativeSelect } from "@/components/ui/native-select";
import { Skeleton } from "@/components/ui/skeleton";
import { useCopy } from "@/hooks/use-copy";
import {
  type CreateIngestTokenResponse,
  createIngestToken,
  type IngestTokenItem,
  listIngestTokens,
  revokeIngestToken,
} from "@/lib/api";

export const INGEST_TOKENS_KEY = ["ingest-tokens"] as const;
const MAX_TOKENS = 10;

const EXPIRY_OPTIONS: { label: string; days: number | null }[] = [
  { label: "無期限", days: null },
  { label: "30 日", days: 30 },
  { label: "90 日", days: 90 },
  { label: "365 日", days: 365 },
];

function formatTime(secs: number | null): string {
  if (secs === null) return "—";
  return new Date(secs * 1000).toLocaleString("ja-JP", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function isExpired(t: IngestTokenItem, nowSecs: number): boolean {
  return t.expires_at !== null && t.expires_at <= nowSecs;
}

/** A ready-to-run request that posts one sample with the new token. */
export function curlExample(origin: string, token: string): string {
  return [
    `curl -X POST ${origin}/api/ingest/heart-rates \\`,
    `  -H "Authorization: Bearer ${token}" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -d '{"samples":[{"bpm":72}]}'`,
  ].join("\n");
}

/**
 * Tokens for self-hosted clients posting to `POST /api/ingest/heart-rates`.
 *
 * The raw token is in the create response only; it is held in component state
 * until the user dismisses it and is never written to the query cache, so a
 * later refetch or another component can never surface it again.
 */
export function IngestTokens() {
  const queryClient = useQueryClient();
  const confirm = useConfirm();
  const [name, setName] = useState("");
  const [expiryIndex, setExpiryIndex] = useState(0);
  const [created, setCreated] = useState<CreateIngestTokenResponse | null>(
    null,
  );
  // The failure is explained inline, next to the token to copy by hand.
  const tokenCopy = useCopy({ toastOnError: false });
  const curlCopy = useCopy();

  const {
    data: tokens,
    isLoading,
    error,
    dataUpdatedAt,
  } = useQuery({
    queryKey: INGEST_TOKENS_KEY,
    queryFn: listIngestTokens,
  });

  const createMutation = useMutation({
    mutationFn: () =>
      createIngestToken({
        name: name.trim(),
        expires_in_days: EXPIRY_OPTIONS[expiryIndex].days,
      }),
    onSuccess: (data) => {
      setCreated(data);
      tokenCopy.reset();
      curlCopy.reset();
      setName("");
      queryClient.invalidateQueries({ queryKey: INGEST_TOKENS_KEY });
    },
  });

  const revokeMutation = useMutation({
    mutationFn: (id: string) => revokeIngestToken(id),
    onSuccess: (_data, id) => {
      if (created?.id === id) setCreated(null);
      queryClient.invalidateQueries({ queryKey: INGEST_TOKENS_KEY });
      toast.success("トークンを失効させました");
    },
  });

  // Expiry is judged as of the last fetch: pure during render, and the list
  // refetches on focus and after every create/revoke anyway.
  const nowSecs = Math.floor(dataUpdatedAt / 1000);
  const activeCount = (tokens ?? []).filter(
    (t) => !isExpired(t, nowSecs),
  ).length;
  const trimmed = name.trim();
  const canCreate =
    !createMutation.isPending &&
    trimmed.length > 0 &&
    [...trimmed].length <= 50 &&
    activeCount < MAX_TOKENS;

  return (
    <div className="space-y-5">
      {created && (
        <div
          role="status"
          className="space-y-3 rounded-lg border border-emerald-400/25 bg-emerald-400/[0.05] p-4"
        >
          <div className="flex items-start justify-between gap-3">
            <p className="text-sm text-emerald-200">
              トークン「{created.name}
              」を発行しました。この値は二度と表示されません。今すぐコピーして安全な場所に保管してください。
            </p>
            <Button
              variant="ghost"
              size="icon-sm"
              className="-mt-1 -mr-1 shrink-0"
              onClick={() => setCreated(null)}
              aria-label="閉じる"
            >
              <X />
            </Button>
          </div>
          <div className="flex items-center gap-2">
            <code
              data-testid="new-ingest-token"
              className="flex-1 rounded-md border bg-black/30 px-3 py-2 font-mono text-xs break-all select-all"
            >
              {created.token}
            </code>
            <Button
              size="sm"
              onClick={() =>
                tokenCopy.copy(created.token, "トークンをコピーしました")
              }
            >
              {tokenCopy.state === "copied" ? (
                <Check aria-hidden="true" />
              ) : (
                <Copy aria-hidden="true" />
              )}
              {tokenCopy.state === "copied" ? "コピーしました" : "コピー"}
            </Button>
          </div>
          {tokenCopy.state === "failed" && (
            <p className="text-sm text-red-400">
              クリップボードにコピーできませんでした。手動で選択してコピーしてください。
            </p>
          )}

          <div className="space-y-2 pt-1">
            <div className="flex items-center justify-between gap-2">
              <p className="flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                <Terminal className="size-3.5" aria-hidden="true" />
                試しに送信する
              </p>
              <Button
                size="sm"
                variant="secondary"
                onClick={() =>
                  curlCopy.copy(
                    curlExample(window.location.origin, created.token),
                    "curl コマンドをコピーしました",
                  )
                }
              >
                {curlCopy.state === "copied" ? (
                  <Check aria-hidden="true" />
                ) : (
                  <Copy aria-hidden="true" />
                )}
                curl コマンドをコピー
              </Button>
            </div>
            <pre className="overflow-x-auto rounded-md border bg-black/40 p-3 font-mono text-[11px] leading-relaxed text-zinc-300">
              {curlExample(window.location.origin, created.token)}
            </pre>
            <p className="text-xs text-muted-foreground">
              成功すると{" "}
              <code className="text-zinc-300">{'{"accepted":1}'}</code>{" "}
              が返り、マイ心拍に 72 BPM が表示されます。
            </p>
          </div>
        </div>
      )}

      <form
        className="grid gap-3 sm:grid-cols-[1fr_9rem_auto] sm:items-end"
        onSubmit={(e) => {
          e.preventDefault();
          if (canCreate) createMutation.mutate();
        }}
      >
        <div className="grid gap-2">
          <Label htmlFor="ingest-token-name">名前</Label>
          <Input
            id="ingest-token-name"
            value={name}
            onChange={(e) => setName(e.target.value)}
            maxLength={50}
            placeholder="例: スマホアプリ"
          />
        </div>
        <div className="grid gap-2">
          <Label htmlFor="ingest-token-expiry">有効期限</Label>
          <NativeSelect
            id="ingest-token-expiry"
            value={expiryIndex}
            onChange={(e) => setExpiryIndex(Number(e.target.value))}
          >
            {EXPIRY_OPTIONS.map((o, i) => (
              <option key={o.label} value={i}>
                {o.label}
              </option>
            ))}
          </NativeSelect>
        </div>
        <Button type="submit" disabled={!canCreate}>
          {createMutation.isPending && (
            <Loader2 className="animate-spin" aria-hidden="true" />
          )}
          {createMutation.isPending ? "発行中..." : "発行"}
        </Button>
      </form>
      {activeCount >= MAX_TOKENS && (
        <p className="text-sm text-amber-300">
          有効なトークンは最大 {MAX_TOKENS}{" "}
          本までです。新しく発行するには既存のものを失効させてください。
        </p>
      )}
      {createMutation.error && (
        <p className="text-sm text-red-400">{createMutation.error.message}</p>
      )}
      {revokeMutation.error && (
        <p className="text-sm text-red-400">{revokeMutation.error.message}</p>
      )}

      {isLoading ? (
        <div className="space-y-2">
          <Skeleton className="h-12 w-full" />
          <Skeleton className="h-12 w-full" />
        </div>
      ) : error ? (
        <p className="text-sm text-red-400">{error.message}</p>
      ) : tokens && tokens.length > 0 ? (
        <ul className="divide-y rounded-lg border">
          {tokens.map((t) => (
            <li
              key={t.id}
              className="flex items-center gap-3 px-3 py-2.5 text-sm"
            >
              <KeyRound
                className="size-4 shrink-0 text-subtle-foreground"
                aria-hidden="true"
              />
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2">
                  <span className="truncate font-medium">{t.name}</span>
                  {isExpired(t, nowSecs) && (
                    <Badge variant="warning">期限切れ</Badge>
                  )}
                </div>
                <div className="mt-0.5 text-xs text-muted-foreground tabular-nums">
                  <code className="font-mono">{t.token_prefix}…</code> ·
                  最終利用: {formatTime(t.last_used_at)}
                  {t.expires_at !== null && (
                    <> · 期限: {formatTime(t.expires_at)}</>
                  )}
                </div>
              </div>
              <Button
                size="sm"
                variant="destructive-outline"
                onClick={async () => {
                  const ok = await confirm({
                    title: `トークン「${t.name}」を失効させますか？`,
                    description:
                      "このトークンを使うクライアントは送信できなくなります。",
                    confirmLabel: "失効する",
                    destructive: true,
                  });
                  if (ok) revokeMutation.mutate(t.id);
                }}
                disabled={revokeMutation.isPending}
                aria-label={`${t.name} を失効`}
              >
                失効
              </Button>
            </li>
          ))}
        </ul>
      ) : (
        <p className="rounded-lg border border-dashed px-3 py-4 text-center text-sm text-muted-foreground">
          トークンはまだありません
        </p>
      )}
    </div>
  );
}
