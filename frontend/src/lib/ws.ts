import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { checkSession, redirectToLogin } from "./http";

/**
 * Close code the gateway sends when the session behind this socket ended:
 * logged out here or on another device, or past its 30-day expiry. The
 * reconnect path checks the session first, finds it gone, and goes to /login
 * — so this never turns into a reconnect loop.
 */
export const CLOSE_SESSION_ENDED = 4401;

/**
 * Close code (1013 Try Again Later) the gateway sends when it could not
 * verify the session for a while (session store unreachable). Says nothing
 * about the session; reconnect with backoff.
 */
export const CLOSE_TRY_AGAIN_LATER = 1013;

/**
 * Close code the gateway sends when the viewer lost permission to see this
 * user or group (visibility set to private, sharing turned off, left or
 * deleted group). Logging in again cannot bring access back, and the upgrade
 * would only be refused again, so the client stops reconnecting.
 */
export const CLOSE_PERMISSION_REVOKED = 4403;

export type CloseAction =
  /**
   * Reconnect with the usual exponential backoff. Every attempt checks the
   * session over HTTP first, so an ended session (4401) lands on /login and
   * an outage (1013, 503) keeps backing off — neither can spin.
   */
  | "reconnect"
  /** Do not reconnect for this path. */
  | "stop";

/** What to do after the socket closed with `code`. */
export function closeAction(code: number): CloseAction {
  return code === CLOSE_PERMISSION_REVOKED ? "stop" : "reconnect";
}

export interface LatestHeartRate {
  user_id: string;
  bpm: number;
  recorded_at: number;
  received_at: number;
}

interface SnapshotMessage {
  type: "snapshot";
  data: Record<string, LatestHeartRate | null>;
}

interface UpdateMessage {
  type: "update";
  data: LatestHeartRate;
}

type ServerMessage = SnapshotMessage | UpdateMessage;

function buildWsUrl(path: string): string {
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  return `${proto}//${location.host}${path}`;
}

// ---------------------------------------------------------------------------
// Shared WebSocket connection hook
// ---------------------------------------------------------------------------

/**
 * Connection state shown to the user.
 *
 * - `connecting`: no socket has opened yet for the current path.
 * - `connected`: the socket is open; updates arrive live.
 * - `reconnecting`: the socket dropped and a retry is pending or in flight.
 *
 * After a 4403 the hook stops for good on that path; the status is left as
 * it was, since `onRevoked` is expected to take the user off the page.
 */
export type WsStatus = "connecting" | "connected" | "reconnecting";

export interface WsHookOptions {
  /**
   * Called once when the gateway closes with 4403 (permission revoked).
   * No reconnect follows. Use it to refetch whatever decides the page's
   * access so it can switch to its forbidden / not-found view.
   */
  onRevoked?: () => void;
}

export interface WsConnectionState {
  reconnectCount: number;
  status: WsStatus;
}

/** Initial reconnect delay; doubled per failure up to {@link MAX_BACKOFF_MS}. */
const INITIAL_BACKOFF_MS = 1000;
const MAX_BACKOFF_MS = 30000;

/**
 * Spread a reconnect delay over [50%, 100%] of `delay`.
 *
 * When ws-gateway restarts every client is dropped in the same instant; with
 * a fixed backoff they would all come back in the same instant too, each
 * doing a session check and an upgrade. Randomising the wait spreads that
 * load out. Never longer than `delay`, so the backoff ceiling still holds.
 */
export function jitterDelay(
  delay: number,
  random: () => number = Math.random,
): number {
  return Math.round(delay * (0.5 + random() * 0.5));
}

interface UseWsConnectionOptions extends WsHookOptions {
  /** WS path (e.g. "/api/ws/me"). null = don't connect. */
  path: string | null;
  /** Called for each incoming server message. */
  onMessage: (msg: ServerMessage) => void;
}

function useWsConnection({
  path,
  onMessage,
  onRevoked,
}: UseWsConnectionOptions): WsConnectionState {
  const [reconnectCount, setReconnectCount] = useState(0);
  // Tagged with the path it belongs to, so a new path reads as `connecting`
  // without having to reset state synchronously inside the effect.
  const [statusState, setStatusState] = useState<{
    path: string | null;
    status: WsStatus;
  }>({ path: null, status: "connecting" });
  const wsRef = useRef<WebSocket | null>(null);
  const hasConnectedRef = useRef(false);
  const wasDisconnectedRef = useRef(false);
  const reconnectTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const backoffRef = useRef(INITIAL_BACKOFF_MS);
  // Latest callbacks, read by the socket handlers without re-running the
  // connection effect when a caller passes a new closure. Updated in a layout
  // effect (not during render) and before any socket event can fire.
  const onMessageRef = useRef(onMessage);
  const onRevokedRef = useRef(onRevoked);
  useLayoutEffect(() => {
    onMessageRef.current = onMessage;
    onRevokedRef.current = onRevoked;
  });

  useEffect(() => {
    if (path === null) return;
    const currentPath = path;

    let cancelled = false;
    // True while `connect` awaits the session check, before a socket exists.
    let checkingSession = false;
    // Set after 4403: no reconnects on this path, not even on wake-up.
    let stopped = false;

    function setStatus(status: WsStatus) {
      if (cancelled) return;
      setStatusState({ path: currentPath, status });
    }

    function scheduleReconnect() {
      if (cancelled) return;
      wasDisconnectedRef.current = true;
      setStatus("reconnecting");
      const delay = jitterDelay(backoffRef.current);
      reconnectTimerRef.current = setTimeout(() => {
        reconnectTimerRef.current = null;
        backoffRef.current = Math.min(backoffRef.current * 2, MAX_BACKOFF_MS);
        connect();
      }, delay);
    }

    async function connect() {
      if (typeof window === "undefined") return;

      if (reconnectTimerRef.current) {
        clearTimeout(reconnectTimerRef.current);
        reconnectTimerRef.current = null;
      }

      // A refused upgrade gives the browser nothing to inspect — `onerror`
      // fires with no status — so an ended session would look exactly like
      // an unreachable server and be retried forever. Asking over plain HTTP
      // first turns that into a decision.
      checkingSession = true;
      const sessionStatus = await checkSession();
      checkingSession = false;
      if (cancelled) return;
      if (sessionStatus === "unauthenticated") {
        redirectToLogin();
        return;
      }
      if (sessionStatus === "unavailable") {
        // Backend trouble, not a logout: back off and retry.
        scheduleReconnect();
        return;
      }

      const ws = new WebSocket(buildWsUrl(currentPath));
      wsRef.current = ws;

      ws.onopen = () => {
        if (cancelled || ws !== wsRef.current) {
          ws.close();
          return;
        }
        if (hasConnectedRef.current && wasDisconnectedRef.current) {
          setReconnectCount((c) => c + 1);
        }
        hasConnectedRef.current = true;
        wasDisconnectedRef.current = false;
        backoffRef.current = INITIAL_BACKOFF_MS;
        setStatus("connected");
      };

      ws.onmessage = (event) => {
        if (ws !== wsRef.current) return;
        try {
          const msg: ServerMessage = JSON.parse(event.data);
          onMessageRef.current(msg);
        } catch {
          // Ignore malformed messages
        }
      };

      ws.onclose = (event) => {
        if (ws !== wsRef.current) return;
        wsRef.current = null;
        if (closeAction(event.code) === "stop") {
          // Access is gone for this path. A new path (e.g. navigating to
          // another user) re-runs this effect and connects afresh.
          stopped = true;
          if (!cancelled) onRevokedRef.current?.();
          return;
        }
        scheduleReconnect();
      };

      ws.onerror = () => {
        ws.close();
      };
    }

    /**
     * Reconnect now instead of waiting out the backoff.
     *
     * After hours in a background tab (or a sleeping laptop) the socket is
     * long gone and the backoff has grown to its ceiling, so the user would
     * come back to a stale page for up to 30 seconds. Coming back is exactly
     * when a fresh attempt is worth making. Only acts when a retry is pending
     * or the socket is already dead; a live or in-flight connection is left
     * alone, so repeated events cannot open duplicates.
     */
    function wakeUp() {
      if (cancelled || stopped || checkingSession) return;
      if (document.visibilityState !== "visible") return;
      const ws = wsRef.current;
      // 2 = CLOSING, 3 = CLOSED: dead, possibly without a close event yet
      // (a page restored from the back/forward cache).
      const socketDead = ws !== null && ws.readyState >= 2;
      if (reconnectTimerRef.current === null && !socketDead) return;
      if (ws) {
        wsRef.current = null;
        ws.close();
        // It never got to report its close; count this as a reconnect.
        wasDisconnectedRef.current = true;
      }
      backoffRef.current = INITIAL_BACKOFF_MS;
      void connect();
    }

    function onPageShow(event: PageTransitionEvent) {
      if (event.persisted) wakeUp();
    }

    document.addEventListener("visibilitychange", wakeUp);
    window.addEventListener("pageshow", onPageShow);
    window.addEventListener("online", wakeUp);

    connect();

    return () => {
      cancelled = true;
      document.removeEventListener("visibilitychange", wakeUp);
      window.removeEventListener("pageshow", onPageShow);
      window.removeEventListener("online", wakeUp);
      if (reconnectTimerRef.current) {
        clearTimeout(reconnectTimerRef.current);
        reconnectTimerRef.current = null;
      }
      const ws = wsRef.current;
      wsRef.current = null;
      ws?.close();
    };
  }, [path]);

  const status = statusState.path === path ? statusState.status : "connecting";
  return { reconnectCount, status };
}

// ---------------------------------------------------------------------------
// /api/ws/me — own heart rate
// ---------------------------------------------------------------------------

export function useMyHeartRateWs(
  options: WsHookOptions = {},
): WsConnectionState & { data: LatestHeartRate | null } {
  const [data, setData] = useState<LatestHeartRate | null>(null);

  const onMessage = useCallback((msg: ServerMessage) => {
    if (msg.type === "snapshot") {
      const values = Object.values(msg.data);
      setData(values[0] ?? null);
    } else if (msg.type === "update") {
      setData(msg.data);
    }
  }, []);

  const { reconnectCount, status } = useWsConnection({
    path: "/api/ws/me",
    onMessage,
    onRevoked: options.onRevoked,
  });

  return { data, reconnectCount, status };
}

// ---------------------------------------------------------------------------
// /api/ws/users/{id} — specific user's heart rate
// ---------------------------------------------------------------------------

export function useUserHeartRateWs(
  userId: string | null,
  options: WsHookOptions = {},
): WsConnectionState & { data: LatestHeartRate | null } {
  const [data, setData] = useState<LatestHeartRate | null>(null);

  // Reset data when userId changes
  const prevUserIdRef = useRef(userId);
  if (prevUserIdRef.current !== userId) {
    prevUserIdRef.current = userId;
    setData(null);
  }

  const onMessage = useCallback((msg: ServerMessage) => {
    if (msg.type === "snapshot") {
      const values = Object.values(msg.data);
      setData(values[0] ?? null);
    } else if (msg.type === "update") {
      setData(msg.data);
    }
  }, []);

  const path = userId ? `/api/ws/users/${userId}` : null;
  const { reconnectCount, status } = useWsConnection({
    path,
    onMessage,
    onRevoked: options.onRevoked,
  });

  return { data, reconnectCount, status };
}

// ---------------------------------------------------------------------------
// /api/ws/groups/{id} — group heart rates
// ---------------------------------------------------------------------------

export function useGroupHeartRateWs(
  groupId: string | null,
  options: WsHookOptions = {},
): WsConnectionState & { data: Map<string, LatestHeartRate> } {
  const [data, setData] = useState<Map<string, LatestHeartRate>>(new Map());

  // Batch pending updates and flush once per animation frame
  const pendingUpdatesRef = useRef<Map<string, LatestHeartRate>>(new Map());
  const rafRef = useRef<number | null>(null);

  const flushUpdates = useCallback(() => {
    rafRef.current = null;
    const pending = pendingUpdatesRef.current;
    if (pending.size === 0) return;
    const batch = new Map(pending);
    pending.clear();
    setData((prev) => {
      const next = new Map(prev);
      for (const [uid, hr] of batch) {
        next.set(uid, hr);
      }
      return next;
    });
  }, []);

  const onMessage = useCallback(
    (msg: ServerMessage) => {
      if (msg.type === "snapshot") {
        // Snapshots are infrequent — apply immediately
        setData((prev) => {
          const next = new Map(prev);
          for (const [userId, item] of Object.entries(msg.data)) {
            if (item) {
              next.set(userId, item);
            } else {
              next.delete(userId);
            }
          }
          return next;
        });
      } else if (msg.type === "update") {
        pendingUpdatesRef.current.set(msg.data.user_id, msg.data);
        if (rafRef.current === null) {
          rafRef.current = requestAnimationFrame(flushUpdates);
        }
      }
    },
    [flushUpdates],
  );

  // Reset data and cancel pending updates when groupId changes (or on unmount)
  // biome-ignore lint/correctness/useExhaustiveDependencies: groupId の変化をトリガーにリセットする (意図的)
  useEffect(() => {
    setData(new Map());
    return () => {
      pendingUpdatesRef.current.clear();
      if (rafRef.current !== null) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
    };
  }, [groupId]);

  const path = groupId ? `/api/ws/groups/${groupId}` : null;
  const { reconnectCount, status } = useWsConnection({
    path,
    onMessage,
    onRevoked: options.onRevoked,
  });

  return { data, reconnectCount, status };
}
