import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPulsoidConnect } from "./api";
import { __resetHttpStateForTests, ApiError, TransientError } from "./http";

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

let assign: ReturnType<typeof vi.fn>;

beforeEach(() => {
  __resetHttpStateForTests();
  assign = vi.fn();
  Object.defineProperty(window, "location", {
    configurable: true,
    value: {
      assign,
      pathname: "/settings",
      search: "",
      href: "http://localhost:3000/settings",
    },
  });
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

/** URLs of every fetch made, in order. */
function calls(fetchMock: ReturnType<typeof vi.fn>): string[] {
  return fetchMock.mock.calls.map((c) => c[0] as string);
}

describe("createPulsoidConnect", () => {
  it("mints the ticket in one request, with no session top-up", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(res(200, { request_id: "r1" }));
    vi.stubGlobal("fetch", fetchMock);

    await expect(createPulsoidConnect("/settings")).resolves.toEqual({
      request_id: "r1",
    });
    expect(calls(fetchMock)).toEqual(["/api/oauth/pulsoid/connect"]);
  });

  it("sends the user to login when the session is gone", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(res(401)));

    await expect(createPulsoidConnect("/settings")).rejects.toBeInstanceOf(
      ApiError,
    );
    expect(assign).toHaveBeenCalledWith("/login?return_to=%2Fsettings");
  });

  it("stays put while the session store is unavailable", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(res(503)));

    await expect(createPulsoidConnect("/settings")).rejects.toBeInstanceOf(
      TransientError,
    );
    expect(assign).not.toHaveBeenCalled();
  });
});
