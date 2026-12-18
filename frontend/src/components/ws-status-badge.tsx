import { cn } from "@/lib/utils";
import type { WsStatus } from "@/lib/ws";

/**
 * Small live/reconnecting indicator for a page fed by a WebSocket.
 *
 * `role="status"` makes screen readers announce the change when the
 * connection drops or comes back, without stealing focus.
 */
export function WsStatusBadge({
  status,
  className,
}: {
  status: WsStatus;
  className?: string;
}) {
  const live = status === "connected";
  const label = live
    ? "Live"
    : status === "connecting"
      ? "接続中..."
      : "再接続中...";
  return (
    <span
      role="status"
      className={cn(
        "inline-flex items-center gap-1.5 rounded-full border px-2 py-0.5 text-xs font-medium",
        live
          ? "border-emerald-400/20 bg-emerald-400/10 text-emerald-300"
          : "border-amber-400/20 bg-amber-400/10 text-amber-300",
        className,
      )}
    >
      <span aria-hidden="true" className="relative flex size-1.5">
        {live && (
          <span className="absolute inline-flex size-full animate-ping-slow rounded-full bg-emerald-400" />
        )}
        <span
          className={cn(
            "relative inline-flex size-1.5 rounded-full",
            live ? "bg-emerald-400" : "animate-pulse bg-amber-400",
          )}
        />
      </span>
      {label}
    </span>
  );
}
