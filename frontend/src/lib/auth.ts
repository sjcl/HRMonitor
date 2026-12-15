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
import { ApiError, TransientError, redirectToLogin } from "./http";
import { getSelfUser, type SelfUser } from "./api";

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
  try {
    return await fetch(url, {
      method: "POST",
      headers: { "X-Requested-With": "hrmonitor" },
    });
  } catch {
    throw new LogoutUnavailableError();
  }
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
 * End every session of this user, on every device, this one included.
 *
 * Same failure rule as {@link logout}. A 401 means this browser's session was
 * already gone, which leaves nothing for it to do: the user ends up at the
 * login page either way.
 */
export async function logoutAll(): Promise<void> {
  const res = await postLogout("/api/auth/logout-all");
  if (!res.ok && res.status !== 401) throw new LogoutUnavailableError();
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
    refetchInterval: (query) => (query.state.status === "error" ? 30_000 : false),
    // Same reasoning: coming back to the tab is a good moment to try again.
    refetchOnWindowFocus: (query) => query.state.status === "error",
  });
}

function useLogoutMutation(mutationFn: () => Promise<void>) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn,
    onSuccess: () => {
      queryClient.clear();
      redirectToLogin();
    },
  });
}

export function useLogout() {
  return useLogoutMutation(logout);
}

export function useLogoutAll() {
  return useLogoutMutation(logoutAll);
}
