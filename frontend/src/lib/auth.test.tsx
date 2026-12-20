import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import type { ReactNode } from "react";
import { MemoryRouter, Route, Routes } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ProtectedRoute } from "../App";
import {
  LogoutAllReauthRequiredError,
  LogoutUnavailableError,
  logout,
  logoutAll,
} from "./auth";
import { __resetHttpStateForTests } from "./http";

function res(
  status: number,
  body: unknown = {},
  ok = status >= 200 && status < 300,
) {
  return { ok, status, json: async () => body } as Response;
}

let assign: ReturnType<typeof vi.fn>;

beforeEach(() => {
  __resetHttpStateForTests();
  assign = vi.fn();
  Object.defineProperty(window, "location", {
    configurable: true,
    value: { assign, pathname: "/me", search: "", href: "http://localhost/me" },
  });
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function wrapper(children: ReactNode) {
  // `useCurrentUser` sets its own `retry` predicate, which overrides any
  // default here — so the retries are real. Only the backoff is removed, to
  // keep the transient-failure case from waiting seconds.
  const client = new QueryClient({
    defaultOptions: { queries: { retryDelay: 0 } },
  });
  return (
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={["/me"]}>{children}</MemoryRouter>
    </QueryClientProvider>
  );
}

const ALICE = {
  id: "u1",
  display_name: "Alice",
  avatar_url: null,
  timezone: "UTC",
  heart_rate_visibility: "group_default",
  heart_rate_zones: null,
};

/** The real gate, wrapped around a page that only signed-in users may see. */
function protectedRoutes() {
  return (
    <Routes>
      <Route element={<ProtectedRoute />}>
        <Route path="/me" element={<p>secret content</p>} />
      </Route>
    </Routes>
  );
}

/** Every response an unauthenticated caller gets. */
function loggedOutFetch() {
  return vi.fn().mockResolvedValue(res(401));
}

/** 503 on the API: the session store is down, not the session. */
function outageFetch() {
  return vi.fn().mockResolvedValue(res(503, {}, false));
}

describe("route protection", () => {
  it("renders the page for an authenticated user", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(200, ALICE)));

    render(wrapper(protectedRoutes()));

    expect(await screen.findByText("secret content")).toBeInTheDocument();
    expect(screen.getByText("Alice")).toBeInTheDocument();
  });

  it("sends a genuinely logged-out user to the login page", async () => {
    vi.stubGlobal("fetch", loggedOutFetch());

    render(wrapper(protectedRoutes()));

    await waitFor(() =>
      expect(assign).toHaveBeenCalledWith("/login?return_to=%2Fme"),
    );
    expect(screen.queryByText("secret content")).not.toBeInTheDocument();
  });

  it("asks once and never tries to refresh", async () => {
    const fetchMock = loggedOutFetch();
    vi.stubGlobal("fetch", fetchMock);

    render(wrapper(protectedRoutes()));

    await waitFor(() => expect(assign).toHaveBeenCalled());
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual(["/api/users/me"]);
  });
});

describe("recovery from a transient outage", () => {
  // Testing Library's async helpers wait on real time, which never passes once
  // the clock is faked — so these tests advance the clock by hand and then
  // assert synchronously.
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  async function tick(ms: number) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });
  }

  it("polls itself back to life once the backend returns", async () => {
    // The regression: the retries run out, and without a poll the screen sits
    // on "retrying..." forever while the backend is already healthy again.
    const fetchMock = outageFetch();
    vi.stubGlobal("fetch", fetchMock);

    render(wrapper(protectedRoutes()));

    // Long enough for the initial attempt and all three retries to settle.
    await tick(1_000);
    expect(screen.getByText(/接続できません/)).toBeInTheDocument();

    fetchMock.mockResolvedValue(res(200, ALICE));
    await tick(30_000);

    expect(screen.getByText("secret content")).toBeInTheDocument();
    expect(assign).not.toHaveBeenCalled();
  });

  it("does not poll while healthy", async () => {
    const fetchMock = vi.fn().mockResolvedValue(res(200, ALICE));
    vi.stubGlobal("fetch", fetchMock);

    render(wrapper(protectedRoutes()));
    await tick(1_000);
    expect(screen.getByText("secret content")).toBeInTheDocument();

    const settled = fetchMock.mock.calls.length;
    await tick(120_000);

    expect(fetchMock.mock.calls.length).toBe(settled);
  });
});

describe("manual retry", () => {
  it("refetches when the user presses the retry button", async () => {
    const fetchMock = outageFetch();
    vi.stubGlobal("fetch", fetchMock);

    render(wrapper(protectedRoutes()));
    const button = await screen.findByRole("button", { name: "再試行" });

    fetchMock.mockResolvedValue(res(200, ALICE));
    fireEvent.click(button);

    expect(await screen.findByText("secret content")).toBeInTheDocument();
    expect(assign).not.toHaveBeenCalled();
  });
});

describe("logout", () => {
  it("resolves when the session is revoked", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(204)));
    await expect(logout()).resolves.toBeUndefined();
  });

  it("posts to the logout endpoint only", async () => {
    const fetchMock = vi.fn().mockResolvedValue(res(204));
    vi.stubGlobal("fetch", fetchMock);
    await logout();
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual(["/api/auth/logout"]);
    expect(fetchMock.mock.calls[0][1]).toMatchObject({ method: "POST" });
  });

  it("fails loudly when the server could not revoke the session", async () => {
    // A 503 means the session is still live. Reporting success would leave
    // the user believing they had logged out when they had not.
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(503, {}, false)));
    await expect(logout()).rejects.toBeInstanceOf(LogoutUnavailableError);
  });

  it("fails loudly on a network error", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("offline")));
    await expect(logout()).rejects.toBeInstanceOf(LogoutUnavailableError);
  });

  it("can be retried after a failure", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(res(503, {}, false))
      .mockResolvedValueOnce(res(204));
    vi.stubGlobal("fetch", fetchMock);

    await expect(logout()).rejects.toBeInstanceOf(LogoutUnavailableError);
    await expect(logout()).resolves.toBeUndefined();
  });
});

describe("logoutAll", () => {
  it("posts to the logout-all endpoint", async () => {
    const fetchMock = vi.fn().mockResolvedValue(res(204));
    vi.stubGlobal("fetch", fetchMock);
    await expect(logoutAll()).resolves.toBeUndefined();
    expect(fetchMock.mock.calls.map((c) => c[0])).toEqual([
      "/api/auth/logout-all",
    ]);
    expect(fetchMock.mock.calls[0][1]).toMatchObject({ method: "POST" });
  });

  it("does not treat 401 as success: nothing was revoked", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(401, {}, false)));
    await expect(logoutAll()).rejects.toBeInstanceOf(
      LogoutAllReauthRequiredError,
    );
  });

  it("fails loudly on 503 or a network error", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(503, {}, false)));
    await expect(logoutAll()).rejects.toBeInstanceOf(LogoutUnavailableError);
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("offline")));
    await expect(logoutAll()).rejects.toBeInstanceOf(LogoutUnavailableError);
  });
});

describe("no browser-side token storage", () => {
  it("keeps localStorage and sessionStorage empty", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(res(200, ALICE)));

    render(wrapper(protectedRoutes()));
    await waitFor(() =>
      expect(screen.getByText("secret content")).toBeInTheDocument(),
    );

    expect(window.localStorage.length).toBe(0);
    expect(window.sessionStorage.length).toBe(0);
  });
});
