import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { __resetHttpStateForTests } from "./http";
import {
  CLOSE_PERMISSION_REVOKED,
  CLOSE_SESSION_ENDED,
  CLOSE_TRY_AGAIN_LATER,
  closeAction,
  jitterDelay,
  useUserHeartRateWs,
} from "./ws";

/**
 * Mostly pins the contract the hook and the gateway share: the close codes and
 * the pre-connect session check. The "close handling" block also mounts the
 * hook, because "stop reconnecting on 4403" and "go to login after 4401" are
 * only observable through it.
 */

class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  onopen: (() => void) | null = null;
  onclose: ((e: { code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  closed = false;

  constructor(public url: string) {
    FakeWebSocket.instances.push(this);
  }

  close() {
    this.closed = true;
  }
}

beforeEach(() => {
  __resetHttpStateForTests();
  FakeWebSocket.instances = [];
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

let assign: ReturnType<typeof vi.fn>;

beforeEach(() => {
  assign = vi.fn();
  Object.defineProperty(window, "location", {
    configurable: true,
    value: {
      assign,
      pathname: "/users/user-1",
      search: "",
      host: "localhost:3000",
      protocol: "http:",
      href: "http://localhost:3000/users/user-1",
    },
  });
});

/** `fetch` stub answering `/api/auth/session` with `status`. */
function sessionAnswers(...statuses: number[]) {
  const fetchMock = vi.fn();
  for (const status of statuses) {
    fetchMock.mockResolvedValueOnce({
      ok: status === 200,
      status,
      json: async () => ({ authenticated: status === 200, expires_at: 0 }),
    });
  }
  // Anything after the listed answers: still signed in.
  fetchMock.mockResolvedValue({
    ok: true,
    status: 200,
    json: async () => ({ authenticated: true, expires_at: 0 }),
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

describe("WebSocket auth contract", () => {
  it("uses the same close codes the gateway sends", () => {
    // ws-gateway emits 4401 when the session ends, 4403 when the view is no
    // longer allowed and 1013 when it cannot verify the session. If the two
    // ever disagree the client would misread one for another.
    expect(CLOSE_SESSION_ENDED).toBe(4401);
    expect(CLOSE_PERMISSION_REVOKED).toBe(4403);
    expect(CLOSE_TRY_AGAIN_LATER).toBe(1013);
  });

  it("keeps the session code distinct from shutdown and in the private range", () => {
    expect(CLOSE_SESSION_ENDED).not.toBe(1001);
    expect(CLOSE_SESSION_ENDED).toBeGreaterThanOrEqual(4000);
    expect(CLOSE_SESSION_ENDED).toBeLessThanOrEqual(4999);
  });
});

/** Mounts the hook and opens its first socket. */
async function openSocket(
  onRevoked?: () => void,
  ...sessionStatuses: number[]
) {
  const fetchMock = sessionAnswers(200, ...sessionStatuses);
  vi.stubGlobal("WebSocket", FakeWebSocket);
  const hook = renderHook(() => useUserHeartRateWs("user-1", { onRevoked }));
  await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
  act(() => FakeWebSocket.instances[0].onopen?.());
  return { ...hook, fetchMock };
}

describe("pre-connect session check", () => {
  it("goes to login instead of connecting when the session is gone", async () => {
    // A rejected WebSocket upgrade gives the browser no status and no body, so
    // an ended session has to be detected over HTTP first.
    const fetchMock = sessionAnswers(401);
    vi.stubGlobal("WebSocket", FakeWebSocket);
    const { unmount } = renderHook(() => useUserHeartRateWs("user-1"));
    await vi.waitFor(() => expect(assign).toHaveBeenCalledTimes(1));
    expect(FakeWebSocket.instances).toHaveLength(0);
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual([
      "/api/auth/session",
    ]);
    unmount();
  });

  it("backs off without logging out while the session store is down", async () => {
    const fetchMock = sessionAnswers(503);
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.useFakeTimers();
    try {
      const { result, unmount } = renderHook(() =>
        useUserHeartRateWs("user-1"),
      );
      await act(() => vi.advanceTimersByTimeAsync(0));
      expect(FakeWebSocket.instances).toHaveLength(0);
      expect(result.current.status).toBe("reconnecting");
      await act(() => vi.advanceTimersByTimeAsync(1_000));
      expect(FakeWebSocket.instances).toHaveLength(1);
      expect(assign).not.toHaveBeenCalled();
      expect(
        fetchMock.mock.calls.every((c) => c[0] === "/api/auth/session"),
      ).toBe(true);
      unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("never requests the removed refresh endpoint", async () => {
    const fetchMock = sessionAnswers(200);
    vi.stubGlobal("WebSocket", FakeWebSocket);
    const { unmount } = renderHook(() => useUserHeartRateWs("user-1"));
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual([
      "/api/auth/session",
    ]);
    unmount();
  });
});

describe("close handling", () => {
  it("stops on 4403 and otherwise reconnects through a session check", () => {
    expect(closeAction(4403)).toBe("stop");
    expect(closeAction(4401)).toBe("reconnect");
    expect(closeAction(1013)).toBe("reconnect");
    expect(closeAction(1001)).toBe("reconnect");
    expect(closeAction(1006)).toBe("reconnect");
  });

  it("goes to login after 4401 once the session check confirms it ended", async () => {
    // Logged out on another device: the gateway closes with 4401, the next
    // session check answers 401, and the hook stops instead of looping.
    const { unmount, fetchMock } = await openSocket(undefined, 401);
    vi.useFakeTimers();
    try {
      FakeWebSocket.instances[0].onclose?.({ code: CLOSE_SESSION_ENDED });
      await vi.advanceTimersByTimeAsync(60_000);
      expect(assign).toHaveBeenCalledTimes(1);
      expect(FakeWebSocket.instances).toHaveLength(1);
      // One check before the first socket, one after the 4401. No more.
      expect(fetchMock).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
      unmount();
    }
  });

  it("backs off (does not spin) when the gateway keeps closing with 1013", async () => {
    const { unmount } = await openSocket();
    vi.useFakeTimers();
    try {
      for (let i = 0; i < 5; i++) {
        const ws = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
        ws.onclose?.({ code: CLOSE_TRY_AGAIN_LATER });
        await vi.advanceTimersByTimeAsync(30_000);
      }
      // One reconnect per close, each after a growing delay; never a burst.
      expect(FakeWebSocket.instances.length).toBe(6);
      expect(assign).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
      unmount();
    }
  });

  it("does not reconnect after 4403, and reports it once", async () => {
    const onRevoked = vi.fn();
    const { unmount } = await openSocket(onRevoked);
    vi.useFakeTimers();
    try {
      FakeWebSocket.instances[0].onclose?.({ code: CLOSE_PERMISSION_REVOKED });
      await vi.advanceTimersByTimeAsync(60_000);
      expect(FakeWebSocket.instances).toHaveLength(1);
      expect(onRevoked).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
      unmount();
    }
  });

  it("still reconnects after an ordinary close", async () => {
    const { unmount } = await openSocket();
    vi.useFakeTimers();
    try {
      FakeWebSocket.instances[0].onclose?.({ code: 1006 });
      await vi.advanceTimersByTimeAsync(1_000);
    } finally {
      vi.useRealTimers();
    }
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2));
    unmount();
  });
});

describe("waking up", () => {
  function setVisibility(state: DocumentVisibilityState) {
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: state,
    });
  }

  afterEach(() => setVisibility("visible"));

  it("reconnects at once when the tab becomes visible, skipping the backoff", async () => {
    const { unmount } = await openSocket();
    vi.useFakeTimers();
    try {
      // Grow the backoff, as hours of failed retries in the background would.
      for (let i = 0; i < 5; i++) {
        FakeWebSocket.instances[FakeWebSocket.instances.length - 1].onclose?.({
          code: 1006,
        });
        await vi.advanceTimersByTimeAsync(30_000);
      }
      const before = FakeWebSocket.instances.length;
      FakeWebSocket.instances[before - 1].onclose?.({ code: 1006 });

      setVisibility("hidden");
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(0);
      expect(FakeWebSocket.instances).toHaveLength(before);

      setVisibility("visible");
      document.dispatchEvent(new Event("visibilitychange"));
      await vi.advanceTimersByTimeAsync(0);
      expect(FakeWebSocket.instances).toHaveLength(before + 1);

      // The pending backoff timer was dropped, not left to fire as well.
      await vi.advanceTimersByTimeAsync(60_000);
      expect(FakeWebSocket.instances).toHaveLength(before + 1);
    } finally {
      vi.useRealTimers();
      unmount();
    }
  });

  it("leaves a live connection alone", async () => {
    const { unmount } = await openSocket();
    act(() => FakeWebSocket.instances[0].onopen?.());
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("online"));
    await new Promise((r) => setTimeout(r, 0));
    expect(FakeWebSocket.instances).toHaveLength(1);
    unmount();
  });

  it("replaces a socket that died in the back/forward cache", async () => {
    const { unmount } = await openSocket();
    const dead = FakeWebSocket.instances[0] as FakeWebSocket & {
      readyState: number;
    };
    dead.readyState = 3; // CLOSED, with no close event delivered
    window.dispatchEvent(
      new PageTransitionEvent("pageshow", { persisted: true }),
    );
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2));
    unmount();
  });

  it("stays stopped after 4403", async () => {
    const { unmount } = await openSocket(vi.fn());
    FakeWebSocket.instances[0].onclose?.({ code: CLOSE_PERMISSION_REVOKED });
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new Event("online"));
    await new Promise((r) => setTimeout(r, 0));
    expect(FakeWebSocket.instances).toHaveLength(1);
    unmount();
  });
});

describe("connection status", () => {
  it("goes connecting → connected → reconnecting → connected", async () => {
    sessionAnswers();
    vi.stubGlobal("WebSocket", FakeWebSocket);

    const { result, unmount } = renderHook(() => useUserHeartRateWs("user-1"));
    expect(result.current.status).toBe("connecting");

    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    act(() => FakeWebSocket.instances[0].onopen?.());
    expect(result.current.status).toBe("connected");

    act(() => FakeWebSocket.instances[0].onclose?.({ code: 1006 }));
    expect(result.current.status).toBe("reconnecting");

    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2), {
      timeout: 2000,
    });
    act(() => FakeWebSocket.instances[1].onopen?.());
    expect(result.current.status).toBe("connected");
    expect(result.current.reconnectCount).toBe(1);
    unmount();
  });

  it("reads connecting while there is nothing to connect to", () => {
    const { result } = renderHook(() => useUserHeartRateWs(null));
    expect(result.current.status).toBe("connecting");
  });
});

describe("jitterDelay", () => {
  it("spreads the delay over 50%-100% of the backoff", () => {
    expect(jitterDelay(1000, () => 0)).toBe(500);
    expect(jitterDelay(1000, () => 0.5)).toBe(750);
    expect(jitterDelay(1000, () => 0.999999)).toBe(1000);
    expect(jitterDelay(30000, () => 0)).toBe(15000);
  });

  it("never exceeds the backoff it was given", () => {
    for (let i = 0; i < 1000; i++) {
      const d = jitterDelay(30000);
      expect(d).toBeGreaterThanOrEqual(15000);
      expect(d).toBeLessThanOrEqual(30000);
    }
  });
});
