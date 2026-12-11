import type { WsStatus } from "@/lib/ws";

/**
 * Small live/reconnecting indicator for a page fed by a WebSocket.
 *
 * `role="status"` makes screen readers announce the change when the
 * connection drops or comes back, without stealing focus.
 */
export function WsStatusBadge({ status }: { status: WsStatus }) {
  const live = status === "connected";
  const label = live ? "Live" : status === "connecting" ? "接続中..." : "再接続中...";
  return (
    <span role="status" className="inline-flex items-center gap-1.5 text-xs text-gray-400">
      <span
        aria-hidden="true"
        className={`h-2 w-2 rounded-full ${live ? "bg-green-500" : "bg-yellow-400 animate-pulse"}`}
      />
      {label}
    </span>
  );
}
