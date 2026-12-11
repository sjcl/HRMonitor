import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  createIngestToken,
  listIngestTokens,
  revokeIngestToken,
  type CreateIngestTokenResponse,
  type IngestTokenItem,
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
  return new Date(secs * 1000).toLocaleString([], {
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

/**
 * Tokens for self-hosted clients posting to `POST /api/ingest/heart-rates`.
 *
 * The raw token is in the create response only; it is held in component state
 * until the user dismisses it and is never written to the query cache, so a
 * later refetch or another component can never surface it again.
 */
export function IngestTokens() {
  const queryClient = useQueryClient();
  const [name, setName] = useState("");
  const [expiryIndex, setExpiryIndex] = useState(0);
  const [created, setCreated] = useState<CreateIngestTokenResponse | null>(null);
  const [copyState, setCopyState] = useState<"idle" | "copied" | "failed">("idle");

  const { data: tokens, isLoading, error, dataUpdatedAt } = useQuery({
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
      setCopyState("idle");
      setName("");
      queryClient.invalidateQueries({ queryKey: INGEST_TOKENS_KEY });
    },
  });

  const revokeMutation = useMutation({
    mutationFn: (id: string) => revokeIngestToken(id),
    onSuccess: (_data, id) => {
      if (created?.id === id) setCreated(null);
      queryClient.invalidateQueries({ queryKey: INGEST_TOKENS_KEY });
    },
  });

  const copy = async () => {
    if (!created) return;
    try {
      await navigator.clipboard.writeText(created.token);
      setCopyState("copied");
    } catch {
      // Clipboard access can be denied (permissions, insecure context). The
      // token is still on screen to copy by hand.
      setCopyState("failed");
    }
  };

  // Expiry is judged as of the last fetch: pure during render, and the list
  // refetches on focus and after every create/revoke anyway.
  const nowSecs = Math.floor(dataUpdatedAt / 1000);
  const activeCount = (tokens ?? []).filter((t) => !isExpired(t, nowSecs)).length;
  const trimmed = name.trim();
  const canCreate =
    !createMutation.isPending &&
    trimmed.length > 0 &&
    [...trimmed].length <= 50 &&
    activeCount < MAX_TOKENS;

  return (
    <div className="border border-gray-800 rounded-lg p-4 space-y-4">
      <p className="text-gray-400 text-sm">
        自前のクライアントから{" "}
        <code className="text-gray-300">POST /api/ingest/heart-rates</code>{" "}
        に心拍数を送信するためのトークンです。
        <code className="text-gray-300">Authorization: Bearer &lt;token&gt;</code>{" "}
        ヘッダで送信してください。
      </p>

      {created && (
        <div
          role="status"
          className="border border-green-700 bg-green-950/40 rounded p-3 space-y-2"
        >
          <p className="text-sm text-green-300">
            トークン「{created.name}」を発行しました。この値は二度と表示されません。今すぐコピーして安全な場所に保管してください。
          </p>
          <div className="flex gap-2 items-center">
            <code
              data-testid="new-ingest-token"
              className="flex-1 bg-gray-900 border border-gray-700 rounded px-3 py-2 text-sm break-all select-all"
            >
              {created.token}
            </code>
            <button
              onClick={copy}
              className="bg-blue-600 hover:bg-blue-700 px-3 py-2 rounded text-sm"
            >
              {copyState === "copied" ? "コピーしました" : "コピー"}
            </button>
          </div>
          {copyState === "failed" && (
            <p className="text-sm text-red-400">
              クリップボードにコピーできませんでした。手動で選択してコピーしてください。
            </p>
          )}
          <button
            onClick={() => setCreated(null)}
            className="text-sm text-gray-400 hover:text-gray-200 underline"
          >
            閉じる
          </button>
        </div>
      )}

      <form
        className="flex flex-wrap gap-2 items-end"
        onSubmit={(e) => {
          e.preventDefault();
          if (canCreate) createMutation.mutate();
        }}
      >
        <div className="flex-1 min-w-48">
          <label htmlFor="ingest-token-name" className="block text-sm text-gray-400 mb-1">
            名前
          </label>
          <input
            id="ingest-token-name"
            type="text"
            value={name}
            onChange={(e) => setName(e.target.value)}
            maxLength={50}
            placeholder="例: スマホアプリ"
            className="bg-gray-800 border border-gray-700 rounded px-3 py-2 w-full text-sm"
          />
        </div>
        <div>
          <label htmlFor="ingest-token-expiry" className="block text-sm text-gray-400 mb-1">
            有効期限
          </label>
          <select
            id="ingest-token-expiry"
            value={expiryIndex}
            onChange={(e) => setExpiryIndex(Number(e.target.value))}
            className="bg-gray-800 border border-gray-700 rounded px-3 py-2 text-sm"
          >
            {EXPIRY_OPTIONS.map((o, i) => (
              <option key={o.label} value={i}>
                {o.label}
              </option>
            ))}
          </select>
        </div>
        <button
          type="submit"
          disabled={!canCreate}
          className="bg-blue-600 hover:bg-blue-700 px-4 py-2 rounded text-sm disabled:opacity-50"
        >
          {createMutation.isPending ? "発行中..." : "発行"}
        </button>
      </form>
      {activeCount >= MAX_TOKENS && (
        <p className="text-sm text-yellow-400">
          有効なトークンは最大 {MAX_TOKENS} 本までです。新しく発行するには既存のものを失効させてください。
        </p>
      )}
      {createMutation.error && (
        <p className="text-sm text-red-400">{createMutation.error.message}</p>
      )}
      {revokeMutation.error && (
        <p className="text-sm text-red-400">{revokeMutation.error.message}</p>
      )}

      {isLoading ? (
        <p className="text-gray-500 text-sm">Loading...</p>
      ) : error ? (
        <p className="text-red-400 text-sm">{error.message}</p>
      ) : tokens && tokens.length > 0 ? (
        <ul className="divide-y divide-gray-800">
          {tokens.map((t) => (
            <li key={t.id} className="py-2 flex items-center gap-3 text-sm">
              <div className="flex-1 min-w-0">
                <div className="font-medium truncate">
                  {t.name}
                  {isExpired(t, nowSecs) && (
                    <span className="ml-2 text-xs text-yellow-400">期限切れ</span>
                  )}
                </div>
                <div className="text-gray-500 text-xs">
                  <code>{t.token_prefix}…</code> ・ 最終利用: {formatTime(t.last_used_at)}
                  {t.expires_at !== null && <> ・ 期限: {formatTime(t.expires_at)}</>}
                </div>
              </div>
              <button
                onClick={() => {
                  if (window.confirm(`トークン「${t.name}」を失効させますか？このトークンを使うクライアントは送信できなくなります。`)) {
                    revokeMutation.mutate(t.id);
                  }
                }}
                disabled={revokeMutation.isPending}
                aria-label={`${t.name} を失効`}
                className="text-red-400 hover:text-red-300 border border-red-900 hover:border-red-700 px-3 py-1 rounded disabled:opacity-50"
              >
                失効
              </button>
            </li>
          ))}
        </ul>
      ) : (
        <p className="text-gray-500 text-sm">トークンはまだありません</p>
      )}
    </div>
  );
}
