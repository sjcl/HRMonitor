/**
 * Client-side view of authentication.
 *
 * There is no session object in the browser and no token in storage: the
 * session token is an HttpOnly cookie that JavaScript cannot read.
 * "Am I logged in?" is therefore answered by asking the API — which is also
 * the only answer worth trusting, since the server enforces authorisation
 * regardless of what the UI believes.
 */

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { getSelfUser, type SelfUser } from "./api";
import {
  ApiError,
  AUTH_PROXY_REDIRECT,
  isAuthProxyRedirect,
  redirectToLogin,
  reloadForReauth,
  TransientError,
} from "./http";

export const CURRENT_USER_KEY = ["current-user"] as const;

/**
 * Begin Discord login.
 *
 * A full navigation rather than a fetch: the endpoint answers with a redirect
 * to Discord, and the browser has to follow it. `tz` seeds the new user's
 * timezone — it replaces the short-lived `browser_tz` cookie the Auth.js
 * adapter used to read, and is validated server-side before it reaches the
 * database.
 */
export function startDiscordLogin(returnTo?: string): void {
  const params = new URLSearchParams();
  if (returnTo) params.set("return_to", returnTo);
  try {
    const tz = Intl.DateTimeFormat().resolvedOptions().timeZone;
    if (tz) params.set("tz", tz);
  } catch {
    // Timezone detection is a nicety; the server defaults to UTC.
  }
  const query = params.toString();
  window.location.assign(`/api/auth/login/discord${query ? `?${query}` : ""}`);
}

/** Thrown when logout could not revoke the session and should be retried. */
export class LogoutUnavailableError extends Error {
  constructor() {
    super("ログアウトできませんでした。時間をおいて再試行してください。");
    this.name = "LogoutUnavailableError";
  }
}

async function postLogout(url: string): Promise<Response> {
  let res: Response;
  try {
    res = await fetch(url, {
      method: "POST",
      headers: { "X-Requested-With": "hrmonitor" },
      redirect: AUTH_PROXY_REDIRECT,
    });
  } catch {
    throw new LogoutUnavailableError();
  }
  if (isAuthProxyRedirect(res)) {
    // The authentication proxy in front of the site wants the user to sign in
    // again; the request never reached the API, so nothing was revoked.
    reloadForReauth();
    throw new LogoutUnavailableError();
  }
  return res;
}

/**
 * End this browser's session.
 *
 * A 503 means the server could not actually revoke the session, so the user is
 * *not* logged out however the UI looks. Surfacing that as an error — rather
 * than clearing local state and navigating away — is the difference between a
 * failed logout the user can retry and one they never learn about while their
 * session stays live for up to 30 days.
 */
export async function logout(): Promise<void> {
  const res = await postLogout("/api/auth/logout");
  if (!res.ok) throw new LogoutUnavailableError();
}

/**
 * Thrown when logout-all was refused because this browser's own session had
 * already ended. Nothing was revoked: the user's *other* sessions are all
 * still live, and only a fresh login can authorise ending them.
 */
export class LogoutAllReauthRequiredError extends Error {
  constructor() {
    super(
      "ログインの有効期限が切れているため、すべての端末からのログアウトは完了していません。",
    );
    this.name = "LogoutAllReauthRequiredError";
  }
}

/** Login-page error code for {@link LogoutAllReauthRequiredError}. */
export const LOGOUT_ALL_INCOMPLETE = "logout_all_incomplete";

/**
 * End every session of this user, on every device, this one included.
 *
 * Same 503 rule as {@link logout}. Unlike logout, a 401 is *not* success:
 * the endpoint authenticates the caller before it revokes anything, so a 401
 * means the request never ran and every other device is still signed in.
 */
export async function logoutAll(): Promise<void> {
  const res = await postLogout("/api/auth/logout-all");
  if (res.status === 401) throw new LogoutAllReauthRequiredError();
  if (!res.ok) throw new LogoutUnavailableError();
}

/** The signed-in user, or `null` when not authenticated. */
export function useCurrentUser() {
  return useQuery<SelfUser | null>({
    queryKey: CURRENT_USER_KEY,
    queryFn: async () => {
      try {
        return await getSelfUser();
      } catch (e) {
        // The session is gone (or there never was one).
        if (e instanceof ApiError && e.status === 401) return null;
        throw e;
      }
    },
    // A transient backend problem should retry rather than resolve to
    // "logged out", which would bounce the user to /login.
    retry: (count, error) => error instanceof TransientError && count < 3,
    staleTime: 60_000,
    // Those three retries take about seven seconds; an outage lasts longer.
    // Once the query has settled into an error the UI would otherwise sit on
    // "retrying..." forever, so keep knocking — but only while it is broken,
    // which leaves the healthy path at zero extra requests.
    refetchInterval: (query) =>
      query.state.status === "error" ? 30_000 : false,
    // Same reasoning: coming back to the tab is a good moment to try again.
    refetchOnWindowFocus: (query) => query.state.status === "error",
  });
}

export function useLogout() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: logout,
    onSuccess: () => {
      queryClient.clear();
      redirectToLogin();
    },
  });
}

/**
 * On success, to the login page. When the session had already ended, also to
 * the login page — but with a message saying the other devices were *not*
 * logged out, and a return path back to settings to run it again. A 503 or
 * network failure is left to the caller (stay put, show an error, retry).
 */
export function useLogoutAll() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: logoutAll,
    onSuccess: () => {
      queryClient.clear();
      redirectToLogin();
    },
    onError: (e) => {
      if (!(e instanceof LogoutAllReauthRequiredError)) return;
      queryClient.clear();
      redirectToLogin({ error: LOGOUT_ALL_INCOMPLETE });
    },
  });
}
