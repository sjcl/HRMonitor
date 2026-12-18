/**
 * The single HTTP client for the whole app.
 *
 * Every call to the Rust API goes through {@link fetchJson}, so there is
 * exactly one place that decides what a failed response means.
 *
 * Authentication is an opaque, server-side session in an HttpOnly cookie. It
 * does not expire under the SPA's feet every few minutes, so there is nothing
 * to refresh and nothing to retry: a 401 means the session is gone (logged
 * out, here or on another device, or past its 30 days) and the user must log
 * in again.
 *
 * The distinction that matters is between *authentication failure* and
 * *infrastructure failure*:
 *
 * - 401: the session is gone. Go to /login.
 * - 403: signed in, but not allowed. The page shows that.
 * - 502 / 503 / 504, or no response at all: the server (often the session
 *   store) is having trouble. The session is probably fine, and bouncing
 *   everyone to the login page would turn a brief outage into a mass logout,
 *   so these become {@link TransientError}, which React Query retries.
 * - A redirect (opaque, see {@link AUTH_PROXY_REDIRECT}): an authentication
 *   proxy in front of the site (e.g. Cloudflare Access) let its own session
 *   expire and now bounces every request to its login page. Reload the page
 *   so that bounce happens as a top-level navigation the user can complete.
 */

export class ApiError extends Error {
  constructor(
    public status: number,
    message: string,
  ) {
    super(message);
    this.name = "ApiError";
  }
}

/** The server or the network is temporarily unavailable — retry, do not log out. */
export class TransientError extends Error {
  constructor(message = "サーバーに一時的に接続できません") {
    super(message);
    this.name = "TransientError";
  }
}

/** Statuses that say "try again later", not "you are not allowed". */
const TRANSIENT_STATUSES = new Set([502, 503, 504]);

let redirecting = false;

/** Test hook: clears the module-level redirect guard. */
export function __resetHttpStateForTests(): void {
  redirecting = false;
}

/**
 * Send the user to the login page, preserving where they were.
 *
 * Guarded so that several simultaneous failures cannot each trigger a
 * navigation. Also a no-op on /login itself: assigning there is a full reload,
 * which re-initialises this module and clears `redirecting`, so a 401 on the
 * login page would otherwise reload forever.
 *
 * `error` is a code the login page explains to the user (see
 * `loginErrorMessage` in pages/login.tsx).
 */
export function redirectToLogin(opts?: { error?: string }): void {
  if (window.location.pathname === "/login") return;
  if (redirecting) return;
  redirecting = true;
  const params = new URLSearchParams();
  if (opts?.error) params.set("error", opts.error);
  params.set("return_to", window.location.pathname + window.location.search);
  window.location.assign(`/login?${params.toString()}`);
}

/**
 * `redirect` mode for every API `fetch`.
 *
 * The API never answers with a redirect itself, so one can only come from an
 * authentication proxy in front of the site (Cloudflare Access and the like)
 * whose session expired while the tab sat idle. Followed automatically, that
 * redirect points at the proxy's login page on another origin, which the
 * CSP (`connect-src 'self'`) blocks: `fetch` rejects with a bare TypeError,
 * indistinguishable from being offline, and the app would retry it as a
 * network blip forever. With `"manual"` the redirect is not followed and the
 * response comes back as `type: "opaqueredirect"`, which we can recognise.
 */
export const AUTH_PROXY_REDIRECT: RequestRedirect = "manual";

/** Whether `res` is a redirect that `fetch` did not follow (see {@link AUTH_PROXY_REDIRECT}). */
export function isAuthProxyRedirect(res: Response): boolean {
  return res.type === "opaqueredirect";
}

/**
 * A document younger than this that still gets redirected is not helped by
 * reloading: the reload already went through the proxy and the API is still
 * redirected (for example the proxy guards `/api/` differently from `/`).
 * Reloading again would loop, so treat it as a transient failure instead.
 */
const REAUTH_RELOAD_MIN_DOCUMENT_AGE_MS = 30_000;

/**
 * Reload the page so an authentication proxy can re-authenticate the user.
 *
 * As a top-level navigation the proxy's redirect is allowed (CSP does not
 * restrict navigations), so the user sees its login page — or, with a still
 * valid identity-provider session, is signed back in silently — and lands on
 * the same URL afterwards. Shares the `redirecting` guard with
 * {@link redirectToLogin} so simultaneous failures navigate once.
 *
 * Returns whether a reload was started.
 */
export function reloadForReauth(): boolean {
  if (redirecting) return true;
  if (performance.now() < REAUTH_RELOAD_MIN_DOCUMENT_AGE_MS) {
    console.warn(
      "API request was redirected right after page load; not reloading again",
    );
    return false;
  }
  redirecting = true;
  window.location.reload();
  return true;
}

async function parseError(res: Response): Promise<ApiError> {
  const body = await res.json().catch(() => ({}) as { error?: string });
  return new ApiError(res.status, body.error || `HTTP ${res.status}`);
}

/**
 * Fetch JSON from the API.
 *
 * `redirectOn401: false` is for the call that *asks* whether the user is
 * signed in: there, a 401 is an answer rather than a failure, and navigating
 * would take the decision away from `ProtectedRoute`.
 */
export async function fetchJson<T>(
  url: string,
  init?: RequestInit,
  opts?: { redirectOn401?: boolean },
): Promise<T> {
  const res = await fetchOk(url, init, opts);
  if (res.status === 204) return undefined as T;
  return res.json() as Promise<T>;
}

/**
 * `fetchJson`, plus the response headers. For endpoints that report metadata
 * out of band, such as `X-Result-Truncated` on capped heart-rate queries.
 */
export async function fetchJsonWithHeaders<T>(
  url: string,
  init?: RequestInit,
  opts?: { redirectOn401?: boolean },
): Promise<{ data: T; headers: Headers }> {
  const res = await fetchOk(url, init, opts);
  return { data: (await res.json()) as T, headers: res.headers };
}

/** Set to "true" by the API when a capped query dropped rows. */
export const RESULT_TRUNCATED_HEADER = "X-Result-Truncated";

async function fetchOk(
  url: string,
  init?: RequestInit,
  opts?: { redirectOn401?: boolean },
): Promise<Response> {
  let res: Response;
  try {
    res = await fetch(url, { ...init, redirect: AUTH_PROXY_REDIRECT });
  } catch {
    // Offline, DNS, connection reset: nothing to say about the session.
    throw new TransientError();
  }

  if (isAuthProxyRedirect(res)) {
    // The page is about to reload; the error only ends this call. If the
    // reload was refused (see reloadForReauth) it is retried like an outage.
    reloadForReauth();
    throw new TransientError();
  }

  if (res.status === 401) {
    if (opts?.redirectOn401 !== false) redirectToLogin();
    throw new ApiError(401, "Unauthorized");
  }
  if (TRANSIENT_STATUSES.has(res.status)) throw new TransientError();
  if (!res.ok) throw await parseError(res);
  return res;
}

/** JSON body helper, so no call site hand-writes the content type. */
export function jsonBody(method: string, data: unknown): RequestInit {
  return {
    method,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(data),
  };
}

export type SessionStatus = "authenticated" | "unauthenticated" | "unavailable";

/**
 * Whether this browser's session is valid right now.
 *
 * Used before opening a WebSocket: a browser cannot read the status of a
 * failed upgrade — the socket just closes, indistinguishably from any other
 * network problem — so without this an ended session would look like an
 * unreachable server and be retried forever.
 */
export async function checkSession(): Promise<SessionStatus> {
  let res: Response;
  try {
    res = await fetch("/api/auth/session", {
      cache: "no-store",
      redirect: AUTH_PROXY_REDIRECT,
    });
  } catch {
    return "unavailable";
  }
  if (isAuthProxyRedirect(res)) {
    // Not our session that ended but the proxy's: reload to let it sign the
    // user back in. Until the page goes, the caller just backs off.
    reloadForReauth();
    return "unavailable";
  }
  if (res.ok) return "authenticated";
  if (res.status === 401) return "unauthenticated";
  // 503 (session store down) and anything else: not a proven logout.
  return "unavailable";
}
