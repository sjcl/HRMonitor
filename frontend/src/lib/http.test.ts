import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  __resetHttpStateForTests,
  ApiError,
  checkSession,
  fetchJson,
  fetchJsonWithHeaders,
  redirectToLogin,
  TransientError,
} from "./http";

/** Minimal `Response` stand-in — only what the client actually reads. */
function res(
  status: number,
  body: unknown = {},
  ok = status >= 200 && status < 300,
): Response {
  return {
    ok,
    status,
    json: async () => body,
  } as Response;
}

/** What `fetch` returns for a redirect under `redirect: "manual"`. */
function opaqueRedirect(): Response {
  return {
    ok: false,
    status: 0,
    type: "opaqueredirect",
    json: async () => ({}),
  } as Response;
}

let assign: ReturnType<typeof vi.fn>;
let reload: ReturnType<typeof vi.fn>;

function stubLocation(pathname: string, search = "") {
  Object.defineProperty(window, "location", {
    configurable: true,
    value: {
      assign,
      reload,
      pathname,
      search,
      href: `http://localhost:3000${pathname}${search}`,
    },
  });
}

beforeEach(() => {
  __resetHttpStateForTests();
  assign = vi.fn();
  reload = vi.fn();
  stubLocation("/me");
  // A tab that has been open for an hour, as in the idle-tab scenario.
  vi.spyOn(performance, "now").mockReturnValue(3_600_000);
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("fetchJson", () => {
  it("returns the parsed body on success", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(200, { id: "u1" })));
    await expect(fetchJson<{ id: string }>("/api/users/me")).resolves.toEqual({
      id: "u1",
    });
  });

  it("returns undefined for 204", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(204)));
    await expect(
      fetchJson("/api/groups/g1", { method: "DELETE" }),
    ).resolves.toBeUndefined();
  });

  it("goes to login on 401, without any refresh request", async () => {
    // The session is server-side and is not refreshed: a 401 means it is
    // gone, and there is nothing to try before asking the user to log in.
    const fetchMock = vi.fn().mockResolvedValue(res(401));
    vi.stubGlobal("fetch", fetchMock);

    await expect(
      fetchJson("/api/users/me/pulsoid-token"),
    ).rejects.toMatchObject({
      status: 401,
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(assign).toHaveBeenCalledWith("/login?return_to=%2Fme");
  });

  it("never calls the removed refresh endpoint", async () => {
    const fetchMock = vi.fn().mockResolvedValue(res(401));
    vi.stubGlobal("fetch", fetchMock);
    await Promise.allSettled([
      fetchJson("/a"),
      fetchJson("/b"),
      fetchJson("/c"),
    ]);
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual(["/a", "/b", "/c"]);
    // Three failures, one navigation.
    expect(assign).toHaveBeenCalledTimes(1);
  });

  it.each([502, 503, 504])(
    "does NOT log the user out on %i: the server is having trouble",
    async (status) => {
      // The whole point of separating 401 from 5xx: a Redis restart must not
      // turn into a mass logout.
      vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(status, {}, false)));
      await expect(fetchJson("/api/users/me")).rejects.toBeInstanceOf(
        TransientError,
      );
      expect(assign).not.toHaveBeenCalled();
    },
  );

  it("treats a network failure as transient", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockRejectedValue(new TypeError("Failed to fetch")),
    );
    await expect(fetchJson("/api/users/me")).rejects.toBeInstanceOf(
      TransientError,
    );
    expect(assign).not.toHaveBeenCalled();
  });

  it("reports a dead session as an error, not a navigation, when asked to", async () => {
    // The "am I signed in?" probe: 401 is an answer. Only ProtectedRoute gets
    // to decide that it means "go to /login".
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(401)));

    await expect(
      fetchJson("/api/users/me", undefined, { redirectOn401: false }),
    ).rejects.toMatchObject({ status: 401 });
    expect(assign).not.toHaveBeenCalled();
  });

  it("keeps a plain 500 an ApiError (not retried as transient)", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(res(500, { error: "boom" }, false)),
    );
    const err = await fetchJson("/api/x").catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect(err).not.toBeInstanceOf(TransientError);
    expect(assign).not.toHaveBeenCalled();
  });

  it("surfaces 403 as an ApiError without navigating", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(res(403, { error: "Not allowed" }, false));
    vi.stubGlobal("fetch", fetchMock);

    await expect(fetchJson("/api/users/other")).rejects.toMatchObject({
      status: 403,
      message: "Not allowed",
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(assign).not.toHaveBeenCalled();
  });
});

describe("redirectToLogin", () => {
  it("preserves the current location as return_to", () => {
    stubLocation("/users/u1", "?period=1h");
    redirectToLogin();
    expect(assign).toHaveBeenCalledWith(
      "/login?return_to=%2Fusers%2Fu1%3Fperiod%3D1h",
    );
  });

  it("does nothing on the login page", () => {
    // Assigning here is a full reload, which re-runs the page's own session
    // query and lands back in this function: a loop the user cannot escape.
    stubLocation("/login");
    redirectToLogin();
    expect(assign).not.toHaveBeenCalled();
  });

  it("does nothing on the login page with a query string", () => {
    // The recursion this prevents: return_to=%2Flogin%3Ferror%3Ddenied, growing
    // on every pass.
    stubLocation("/login", "?error=denied");
    redirectToLogin();
    expect(assign).not.toHaveBeenCalled();
  });

  it("navigates only once for a burst of failures", () => {
    redirectToLogin();
    redirectToLogin();
    expect(assign).toHaveBeenCalledTimes(1);
  });
});

describe("checkSession", () => {
  it("asks the session endpoint, uncached", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue(res(200, { authenticated: true, expires_at: 1 }));
    vi.stubGlobal("fetch", fetchMock);
    await expect(checkSession()).resolves.toBe("authenticated");
    expect(fetchMock).toHaveBeenCalledWith("/api/auth/session", {
      cache: "no-store",
      redirect: "manual",
    });
  });

  it("reports 401 as unauthenticated", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(401)));
    await expect(checkSession()).resolves.toBe("unauthenticated");
  });

  it("reports 503 and network failures as unavailable, not as a logout", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(503, {}, false)));
    await expect(checkSession()).resolves.toBe("unavailable");
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("offline")));
    await expect(checkSession()).resolves.toBe("unavailable");
  });

  it("never navigates by itself", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(401)));
    await checkSession();
    expect(assign).not.toHaveBeenCalled();
  });
});

describe("authentication proxy redirect", () => {
  // An auth proxy in front of the site (Cloudflare Access) whose own session
  // expired answers every API call with a 302 to its login page. Followed,
  // that is a cross-origin fetch the CSP blocks — a TypeError that looked
  // like being offline and was retried forever.

  it("does not follow redirects on API calls", async () => {
    const fetchMock = vi.fn().mockResolvedValue(res(200, {}));
    vi.stubGlobal("fetch", fetchMock);
    await fetchJson("/api/groups/g1", { method: "GET" });
    expect(fetchMock).toHaveBeenCalledWith("/api/groups/g1", {
      method: "GET",
      redirect: "manual",
    });
  });

  it("reloads the page once for a burst of redirected requests", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(opaqueRedirect()));
    const results = await Promise.allSettled([
      fetchJson("/a"),
      fetchJson("/b"),
      checkSession(),
    ]);
    expect(results[0]).toMatchObject({ status: "rejected" });
    expect(results[2]).toEqual({ status: "fulfilled", value: "unavailable" });
    expect(reload).toHaveBeenCalledTimes(1);
    expect(assign).not.toHaveBeenCalled();
  });

  it("reloads from the WebSocket's session check too", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(opaqueRedirect()));
    await expect(checkSession()).resolves.toBe("unavailable");
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("does not reload again right after a reload", async () => {
    // The reload went through the proxy and the API is still redirected:
    // reloading again would loop. Fall back to retrying as an outage.
    vi.mocked(performance.now).mockReturnValue(5_000);
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(opaqueRedirect()));
    await expect(fetchJson("/api/users/me")).rejects.toBeInstanceOf(
      TransientError,
    );
    expect(reload).not.toHaveBeenCalled();
  });
});

describe("fetchJsonWithHeaders", () => {
  it("returns the parsed body and the response headers", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue({
        ok: true,
        status: 200,
        json: async () => [1, 2],
        headers: new Headers({ "X-Result-Truncated": "true" }),
      } as unknown as Response),
    );
    const { data, headers } = await fetchJsonWithHeaders<number[]>("/api/x");
    expect(data).toEqual([1, 2]);
    expect(headers.get("x-result-truncated")).toBe("true");
  });

  it("throws ApiError on failure like fetchJson", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(res(400, { error: "bad" })),
    );
    await expect(fetchJsonWithHeaders("/api/x")).rejects.toMatchObject({
      status: 400,
      message: "bad",
    });
  });
});
