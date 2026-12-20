import {
  ApiError,
  fetchJson,
  fetchJsonWithHeaders,
  jsonBody,
  RESULT_TRUNCATED_HEADER,
} from "./http";

// Re-exported: components catch ApiError to render 403/404 states.
export { ApiError, TransientError } from "./http";

// --- Types ---

export type HeartRateVisibility = "group_default" | "private";

/**
 * A user's own zone names (low to high) and the three BPM boundaries between
 * them. `null` on a user = the built-in defaults (`lib/zones.ts`).
 */
export interface HeartRateZoneSettings {
  labels: [string, string, string, string];
  thresholds: [number, number, number];
}

export interface SelfUser {
  id: string;
  display_name: string;
  avatar_url: string | null;
  timezone: string;
  heart_rate_visibility: HeartRateVisibility;
  heart_rate_zones: HeartRateZoneSettings | null;
}

export interface HeartRateProfile {
  id: string;
  display_name: string;
  avatar_url: string | null;
  timezone: string;
  heart_rate_zones: HeartRateZoneSettings | null;
}

export interface PulsoidTokenStatus {
  source: "oauth" | "manual";
  connection_state: "pending" | "connected" | "error";
  state_updated_at: number;
  last_connected_at: number | null;
  last_error: string | null;
}

export interface TokenMutationResult {
  status: "syncing";
}

export interface HeartRateRecord {
  bpm: number;
  timestamp: number;
}

// --- API functions ---

/**
 * Also the "am I signed in?" probe, so a 401 must come back as an error for
 * the caller to interpret — never as a navigation. `/login` renders this very
 * query, and redirecting from here would reload that page forever.
 */
export function getSelfUser() {
  return fetchJson<SelfUser>(`/api/users/me`, undefined, {
    redirectOn401: false,
  });
}

export function getHeartRateProfile(userId: string) {
  return fetchJson<HeartRateProfile>(`/api/users/${userId}/heart-rate-profile`);
}

export function updateUser(data: {
  display_name?: string;
  timezone?: string;
  heart_rate_visibility?: HeartRateVisibility;
  /** `null` resets to the defaults; omit to leave unchanged. */
  heart_rate_zones?: HeartRateZoneSettings | null;
}) {
  return fetchJson<SelfUser>(`/api/users/me`, jsonBody("PATCH", data));
}

/**
 * `null` when the user has no Pulsoid connection. Goes through the shared
 * client like everything else, so a 401 / 503 is handled the same way.
 */
export async function getPulsoidToken(): Promise<PulsoidTokenStatus | null> {
  try {
    return await fetchJson<PulsoidTokenStatus>(`/api/users/me/pulsoid-token`);
  } catch (e) {
    if (e instanceof ApiError && e.status === 404) return null;
    throw e;
  }
}

/**
 * Mint the ticket that hands the browser off to Pulsoid's consent screen.
 *
 * The session is good for 30 days from login and is not extended, so there is
 * nothing to top up before leaving for the consent screen.
 */
export function createPulsoidConnect(returnTo?: string) {
  return fetchJson<{ request_id: string }>(
    "/api/oauth/pulsoid/connect",
    jsonBody("POST", { return_to: returnTo ?? "/settings" }),
  );
}

export function setManualPulsoidToken(accessToken: string) {
  return fetchJson<TokenMutationResult>(
    `/api/users/me/pulsoid-token`,
    jsonBody("PUT", { access_token: accessToken }),
  );
}

export function deletePulsoidToken() {
  return fetchJson<TokenMutationResult>(`/api/users/me/pulsoid-token`, {
    method: "DELETE",
  });
}

// --- Ingest tokens (self-hosted heart-rate clients) ---

export interface IngestTokenItem {
  id: string;
  name: string;
  /** First characters of the token (`hrm_` + 8), safe to display. */
  token_prefix: string;
  created_at: number;
  last_used_at: number | null;
  /** `null`: never expires. */
  expires_at: number | null;
}

export interface CreateIngestTokenResponse extends IngestTokenItem {
  /** The raw token. Returned by the create call only, never again. */
  token: string;
}

export function listIngestTokens() {
  return fetchJson<IngestTokenItem[]>(`/api/users/me/ingest-tokens`);
}

export function createIngestToken(data: {
  name: string;
  expires_in_days: number | null;
}) {
  return fetchJson<CreateIngestTokenResponse>(
    `/api/users/me/ingest-tokens`,
    jsonBody("POST", data),
  );
}

export function revokeIngestToken(id: string) {
  return fetchJson<void>(
    `/api/users/me/ingest-tokens/${encodeURIComponent(id)}`,
    { method: "DELETE" },
  );
}

export interface DailyStats {
  day: string;
  avg_bpm: number;
  min_bpm: number;
  max_bpm: number;
  count: number;
}

export function getDailyStats(userId: string, date: string) {
  return fetchJson<DailyStats | null>(
    `/api/users/${userId}/heart-rates/daily-stats?date=${date}`,
  );
}

export interface MinuteStats {
  timestamp: number;
  avg_bpm: number;
  min_bpm: number;
  max_bpm: number;
  sample_count: number;
}

/**
 * `&to=<unix secs>` for a past window, nothing for live. The server clamps a
 * future `to` to now, so a slightly-ahead client clock is harmless.
 */
export function windowParam(to?: number): string {
  return to === undefined ? "" : `&to=${Math.floor(to)}`;
}

export function getMinuteStats(userId: string, period: string, to?: number) {
  return fetchJson<MinuteStats[]>(
    `/api/users/${userId}/heart-rates/minute-stats?period=${period}${windowParam(to)}`,
  );
}

export function getMinuteStatsByDate(userId: string, date: string) {
  return fetchJson<MinuteStats[]>(
    `/api/users/${userId}/heart-rates/minute-stats/by-date?date=${date}`,
  );
}

export function getHeartRates(userId: string, period: string, to?: number) {
  return fetchJson<HeartRateRecord[]>(
    `/api/users/${userId}/heart-rates?period=${period}${windowParam(to)}`,
  );
}

/**
 * Raw samples for one local day. The server caps the result (earliest rows
 * kept) and sets `X-Result-Truncated` when it had to drop later ones.
 */
export async function getHeartRatesByDate(
  userId: string,
  date: string,
): Promise<{ records: HeartRateRecord[]; truncated: boolean }> {
  const { data, headers } = await fetchJsonWithHeaders<HeartRateRecord[]>(
    `/api/users/${userId}/heart-rates/by-date?date=${date}`,
  );
  return {
    records: data,
    truncated: headers.get(RESULT_TRUNCATED_HEADER) === "true",
  };
}
