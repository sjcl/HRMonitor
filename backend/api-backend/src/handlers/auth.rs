//! Discord login, logout, "log out everywhere", and session probing.
//!
//! These are the only endpoints that create or revoke sessions. Everything
//! else authenticates through `common::auth::require_auth`, which looks the
//! session up in Redis and never writes.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Json, http::HeaderValue};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subtle::ConstantTimeEq;

use common::auth::{AuthConfig, AuthContext, AuthFailure, session_id_from_headers};
use common::error::AppError;
use common::redis_keys::{OAUTH_STATE_TTL_SECS, discord_oauth_state_key};
use common::session::{self, AuthSession};
use common::time::unix_now_secs;

use crate::AppState;
use crate::cookies::{self, ALL_KINDS, CookieKind};

/// Where an unspecified `return_to` lands.
const DEFAULT_RETURN_TO: &str = "/me";

// ---------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------

/// Every response from this module is uncacheable.
///
/// These bodies and `Set-Cookie` headers are per-user credentials; a shared
/// cache holding one would hand someone else's session out.
fn no_store(resp: &mut Response) {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
}

/// Ask the browser to drop its HTTP cache for this origin.
///
/// Finalized heart-rate history is kept in the browser's private cache for an
/// hour (`cache_control::finalized_json`). `Vary: Cookie` already keeps it from
/// the next login, but on a shared machine it should not stay on disk either.
/// Only `"cache"`: `"cookies"` would also wipe cookies of other tabs' newer
/// logins, and the cookies we own are cleared explicitly. Honored only over
/// HTTPS (a secure context), which is how the site is served.
fn clear_site_cache(resp: &mut Response) {
    resp.headers_mut().insert(
        HeaderName::from_static("clear-site-data"),
        HeaderValue::from_static("\"cache\""),
    );
}

fn append_cookie(resp: &mut Response, value: HeaderValue) {
    resp.headers_mut().append(header::SET_COOKIE, value);
}

/// Clear every cookie we have ever set. Only for an explicit logout /
/// logout-all (204): a passive 401 elsewhere never clears the
/// session cookie, since it might belong to a newer login in another tab.
fn clear_all_cookies(resp: &mut Response, cfg: &AuthConfig) {
    for kind in ALL_KINDS {
        append_cookie(resp, cookies::clear(cfg, kind));
    }
}

/// 503 for a session store that could not answer. Cookies are left alone:
/// this is our outage, not the end of the user's session.
fn store_unavailable() -> Response {
    let mut resp = AppError::ServiceUnavailable("Session store unavailable".into()).into_response();
    no_store(&mut resp);
    resp
}

// ---------------------------------------------------------------------------
// return_to validation
// ---------------------------------------------------------------------------

/// Resolve a caller-supplied `return_to` against our own origin.
///
/// Parsing against a fixed base and comparing origins is the reliable check;
/// substring tests for `//` or `://` miss encodings that browsers still follow.
/// Backslashes and control characters are rejected outright because browsers
/// disagree about how to normalise them, and a disagreement between our parser
/// and the browser's is exactly what an open-redirect needs.
///
/// Returns a path (plus query), never an absolute URL, so the caller cannot
/// echo attacker-controlled text straight into `Location`.
pub fn validate_return_to(base: &url::Url, candidate: Option<&str>) -> String {
    let Some(raw) = candidate else {
        return DEFAULT_RETURN_TO.to_string();
    };
    if raw.is_empty()
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control())
        || !raw.starts_with('/')
    {
        return DEFAULT_RETURN_TO.to_string();
    }
    let Ok(resolved) = base.join(raw) else {
        return DEFAULT_RETURN_TO.to_string();
    };
    if resolved.origin() != base.origin() {
        return DEFAULT_RETURN_TO.to_string();
    }
    match resolved.query() {
        Some(q) => format!("{}?{q}", resolved.path()),
        None => resolved.path().to_string(),
    }
}

// ---------------------------------------------------------------------------
// PKCE
// ---------------------------------------------------------------------------

fn random_b64(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::fill(bytes.as_mut_slice());
    URL_SAFE_NO_PAD.encode(bytes)
}

/// S256 challenge for a verifier (RFC 7636 §4.2).
pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// hex SHA-256 of the OAuth nonce. The nonce is 256 random bits, so a plain
/// hash is enough to keep a Redis dump from being replayable as a callback.
fn hash_nonce(nonce: &str) -> String {
    hex::encode(Sha256::digest(nonce.as_bytes()))
}

// ---------------------------------------------------------------------------
// GET /api/auth/login/discord
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    pub return_to: Option<String>,
    /// Browser IANA timezone, used to seed `users.timezone` on first login.
    pub tz: Option<String>,
}

/// Ticket held in Redis for the duration of an authorization request.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscordOAuthTicket {
    pub code_verifier: String,
    /// SHA-256 of the nonce placed in the browser's cookie. Storing the hash
    /// means a Redis dump cannot be replayed as a valid callback.
    pub nonce_hash: String,
    pub return_to: String,
    pub timezone: Option<String>,
    pub created_at: i64,
}

pub async fn login_discord(
    State(state): State<Arc<AppState>>,
    Query(q): Query<LoginQuery>,
) -> Result<Response, AppError> {
    let return_to = validate_return_to(&state.public_origin, q.return_to.as_deref());
    // Validated here so a bad value never reaches the database, and re-validated
    // after the round trip through Redis.
    let timezone =
        q.tz.as_deref()
            .and_then(|tz| crate::validation::validate_timezone(tz).ok())
            .map(str::to_string);

    let oauth_state = random_b64(32);
    let nonce = random_b64(32);
    let code_verifier = random_b64(32);
    let challenge = pkce_challenge(&code_verifier);

    let ticket = DiscordOAuthTicket {
        code_verifier,
        nonce_hash: hash_nonce(&nonce),
        return_to,
        timezone,
        created_at: unix_now_secs(),
    };

    let mut redis = state.redis.clone();
    let payload = serde_json::to_string(&ticket).expect("ticket serialisation is infallible");
    // NX guards against a colliding `state`; astronomically unlikely, free to check.
    let stored: Option<String> = redis::cmd("SET")
        .arg(discord_oauth_state_key(&oauth_state))
        .arg(payload)
        .arg("NX")
        .arg("EX")
        .arg(OAUTH_STATE_TTL_SECS)
        .query_async(&mut redis)
        .await
        .map_err(|e| {
            tracing::error!("Failed to store OAuth ticket: {e}");
            AppError::Internal("Login temporarily unavailable".into())
        })?;
    if stored.is_none() {
        return Err(AppError::Internal("Login temporarily unavailable".into()));
    }

    let url = state
        .discord_oauth
        .authorization_url(&oauth_state, &challenge);

    let mut resp = Redirect::to(&url).into_response();
    no_store(&mut resp);
    // Binds this authorization request to this browser (RFC 9700 §2.1): without
    // it, an attacker could complete their own login in a victim's session by
    // getting the victim to follow the callback URL.
    append_cookie(
        &mut resp,
        cookies::set(
            &state.auth_config,
            CookieKind::OAuth,
            &nonce,
            OAUTH_STATE_TTL_SECS,
        ),
    );
    Ok(resp)
}

// ---------------------------------------------------------------------------
// GET /api/auth/callback/discord
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

pub async fn callback_discord(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let outcome = callback_inner(&state, &headers, q).await;

    // One exit point, so the short-lived OAuth cookie is cleared on every path,
    // success or failure — including the early returns inside `callback_inner`.
    let mut resp = match outcome {
        Ok(done) => {
            let mut resp = Redirect::to(&done.return_to).into_response();
            append_cookie(
                &mut resp,
                cookies::set(
                    &state.auth_config,
                    CookieKind::Session,
                    &done.session_token,
                    done.session_max_age,
                ),
            );
            // Migration: a browser logging in for the first time since the
            // JWT era still holds a refresh cookie nothing reads any more.
            append_cookie(
                &mut resp,
                cookies::clear(&state.auth_config, CookieKind::LegacyRefresh),
            );
            resp
        }
        Err(reason) => {
            tracing::warn!(reason, "Discord login failed");
            Redirect::to(&format!("/login?error={reason}")).into_response()
        }
    };
    append_cookie(
        &mut resp,
        cookies::clear(&state.auth_config, CookieKind::OAuth),
    );
    no_store(&mut resp);
    resp
}

struct LoginComplete {
    return_to: String,
    session_token: String,
    session_max_age: i64,
}

async fn callback_inner(
    state: &AppState,
    headers: &HeaderMap,
    q: CallbackQuery,
) -> Result<LoginComplete, &'static str> {
    if q.error.is_some() {
        return Err("denied");
    }
    let (Some(code), Some(oauth_state)) = (q.code, q.state) else {
        return Err("invalid_request");
    };

    let nonce = common::auth::cookie_value(
        common::auth::cookie_header(headers),
        &state.auth_config.oauth_cookie_name,
    )
    .ok_or("missing_state_cookie")?;

    let mut redis = state.redis.clone();
    // GETDEL: the ticket is consumed exactly once. A replayed callback finds
    // nothing, so "already used" and "expired" collapse into one failure.
    let raw: Option<String> = redis
        .get_del(discord_oauth_state_key(&oauth_state))
        .await
        .map_err(|e| {
            tracing::error!("Failed to consume OAuth ticket: {e}");
            "unavailable"
        })?;
    let ticket: DiscordOAuthTicket =
        serde_json::from_str(&raw.ok_or("invalid_state")?).map_err(|_| "invalid_state")?;

    // Constant-time: this is the check that binds the flow to this browser.
    let presented = hash_nonce(&nonce);
    if !bool::from(presented.as_bytes().ct_eq(ticket.nonce_hash.as_bytes())) {
        return Err("invalid_state");
    }

    let access = state
        .discord_oauth
        .exchange_code(&code, &ticket.code_verifier)
        .await
        .map_err(|e| {
            tracing::warn!("Discord code exchange failed: {e}");
            "exchange_failed"
        })?;
    let user = state.discord_oauth.fetch_user(&access).await.map_err(|e| {
        tracing::warn!("Discord identify failed: {e}");
        "exchange_failed"
    })?;
    // `access` is dropped here: Discord tokens are never persisted.

    // Re-validate: Redis is our own store, but a timezone that fails validation
    // now (e.g. after a tzdata change) must not reach the DB.
    let timezone = ticket
        .timezone
        .as_deref()
        .and_then(|tz| crate::validation::validate_timezone(tz).ok())
        .map(str::to_string)
        .unwrap_or_else(|| "UTC".to_string());

    let user_id = upsert_discord_user(&state.db, &user, &timezone)
        .await
        .map_err(|e| {
            tracing::error!("Discord user upsert failed: {e}");
            "unavailable"
        })?;

    let now = unix_now_secs();

    // A session this browser already had is ended rather than left behind:
    // the login replaces it. Best effort — the new session does not depend on
    // it, and the old one still expires on its own.
    if let Some(previous) = session_id_from_headers(headers, &state.auth_config)
        && let Err(e) = session::revoke(&mut redis, &previous, now).await
    {
        tracing::warn!(error = %e, "Could not revoke the session replaced by a new login");
    }

    // Always a brand-new token: nothing the browser presented is adopted, so
    // a planted cookie cannot become someone's logged-in session.
    let created = session::create(&mut redis, &user_id, now)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to create session");
            "unavailable"
        })?;

    Ok(LoginComplete {
        return_to: ticket.return_to,
        session_max_age: cookies::session_max_age(created.session.expires_at, now),
        session_token: created.token,
    })
}

/// Find or create the local user behind a Discord account.
///
/// The advisory lock serialises concurrent *first* logins for the same Discord
/// account. Without it the unique constraint on
/// `accounts (provider, provider_account_id)` protects the data but one of the
/// two racers gets a 500 instead of logging in.
///
/// Existing users keep their `timezone`: it is theirs to change in settings,
/// and a login should not overwrite it from a browser hint.
async fn upsert_discord_user(
    db: &sqlx::PgPool,
    user: &common::discord_oauth::DiscordUser,
    timezone: &str,
) -> Result<String, sqlx::Error> {
    let display_name = user.display_name();
    let avatar_url = user.avatar_url();

    let mut tx = db.begin().await?;

    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('discord:' || $1, 0))")
        .bind(&user.id)
        .execute(&mut *tx)
        .await?;

    let existing: Option<String> = sqlx::query_scalar(
        "SELECT user_id FROM accounts WHERE provider = 'discord' AND provider_account_id = $1",
    )
    .bind(&user.id)
    .fetch_optional(&mut *tx)
    .await?;

    let user_id = match existing {
        Some(id) => {
            sqlx::query(
                "UPDATE accounts SET provider_name = $1, provider_image = $2, updated_at = now()
                 WHERE provider = 'discord' AND provider_account_id = $3",
            )
            .bind(display_name)
            .bind(&avatar_url)
            .bind(&user.id)
            .execute(&mut *tx)
            .await?;
            id
        }
        None => {
            let id: String = sqlx::query_scalar(
                "INSERT INTO users (display_name, timezone) VALUES ($1, $2) RETURNING id",
            )
            .bind(display_name)
            .bind(timezone)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO accounts (user_id, provider, provider_account_id, account_type,
                                       provider_name, provider_image)
                 VALUES ($1, 'discord', $2, 'oauth', $3, $4)",
            )
            .bind(&id)
            .bind(&user.id)
            .bind(display_name)
            .bind(&avatar_url)
            .execute(&mut *tx)
            .await?;
            id
        }
    };

    tx.commit().await?;
    Ok(user_id)
}

// ---------------------------------------------------------------------------
// POST /api/auth/logout
// ---------------------------------------------------------------------------

/// End this browser's session and clear its cookies.
///
/// Not behind `require_auth`: logging out must work, and answer the same way,
/// whether or not the session is still valid. Presenting the token is the
/// proof of holding it — the id is derived from it, so nobody can end a
/// session they do not have.
///
/// Idempotent. A missing, malformed, unknown or already-revoked session all
/// answer 204 with cookies cleared. Only a store failure differs: then the
/// session may still be live, so the answer is 503 and the cookie stays, for
/// the client to retry rather than believe it has logged out.
///
/// The deletion also publishes the revocation, which closes this session's
/// WebSockets (see ws-gateway).
pub async fn logout<S: AuthContext>(State(state): State<Arc<S>>, headers: HeaderMap) -> Response {
    let cfg = state.auth_config();
    if let Some(id) = session_id_from_headers(&headers, cfg) {
        let mut redis = state.session_store().clone();
        if let Err(e) = session::revoke(&mut redis, &id, unix_now_secs()).await {
            tracing::error!(error = %e, "Logout failed to revoke session");
            let mut resp = store_unavailable();
            // Short-lived and irrelevant to the session; it goes either way.
            append_cookie(&mut resp, cookies::clear(cfg, CookieKind::OAuth));
            return resp;
        }
    }

    let mut resp = StatusCode::NO_CONTENT.into_response();
    clear_all_cookies(&mut resp, cfg);
    clear_site_cache(&mut resp);
    no_store(&mut resp);
    resp
}

// ---------------------------------------------------------------------------
// POST /api/auth/logout-all
// ---------------------------------------------------------------------------

/// End every session of the signed-in user, this one included.
///
/// Behind `require_auth`, so only a holder of a live session can do this, and
/// only to their own account. Other users' sessions are untouched: the script
/// only reads this user's index. Every ended session is announced, which
/// closes all of the user's WebSockets.
pub async fn logout_all<S: AuthContext>(
    State(state): State<Arc<S>>,
    Extension(session): Extension<AuthSession>,
) -> Response {
    let cfg = state.auth_config();
    let mut redis = state.session_store().clone();
    match session::revoke_all(&mut redis, &session.user_id).await {
        Ok(count) => {
            tracing::info!(user_id = %session.user_id, count, "Logged out everywhere");
            let mut resp = StatusCode::NO_CONTENT.into_response();
            clear_all_cookies(&mut resp, cfg);
            clear_site_cache(&mut resp);
            no_store(&mut resp);
            resp
        }
        Err(e) => {
            tracing::error!(error = %e, "Logout-all failed to revoke sessions");
            store_unavailable()
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/auth/session
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SessionInfo {
    pub authenticated: bool,
    pub expires_at: i64,
}

/// Report whether this browser's session is valid, and until when.
///
/// The same Redis lookup `require_auth` does. Exists for the WebSocket path: a
/// browser cannot read the status of a failed upgrade, so the SPA asks here
/// first, and can tell "log in again" (401) from "the server is having
/// trouble" (503) before it opens a socket.
///
/// Read-only with respect to the session cookie, on every outcome. A 401 must
/// not clear it: with several tabs open, a slow 401 for an old session can
/// arrive after another tab has logged in, and clearing the cookie then would
/// throw away the *new* session. Ending a session is left to logout and
/// logout-all. (The JWT era's refresh cookie is still dropped: nothing sets it
/// any more, so clearing it cannot race with anything.)
pub async fn session<S: AuthContext>(State(state): State<Arc<S>>, headers: HeaderMap) -> Response {
    let mut resp = match common::auth::authenticate(state.as_ref(), &headers).await {
        Ok(s) => {
            let mut resp = Json(SessionInfo {
                authenticated: true,
                expires_at: s.expires_at,
            })
            .into_response();
            // Migration: drop a leftover refresh cookie while we are here.
            if common::auth::cookie_value(
                common::auth::cookie_header(&headers),
                &state.auth_config().legacy_refresh_cookie_name,
            )
            .is_some()
            {
                append_cookie(
                    &mut resp,
                    cookies::clear(state.auth_config(), CookieKind::LegacyRefresh),
                );
            }
            resp
        }
        Err(AuthFailure::Unauthenticated) => {
            let mut resp = AppError::from(AuthFailure::Unauthenticated).into_response();
            append_cookie(
                &mut resp,
                cookies::clear(state.auth_config(), CookieKind::LegacyRefresh),
            );
            resp
        }
        Err(AuthFailure::Unavailable) => return store_unavailable(),
    };
    no_store(&mut resp);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> url::Url {
        url::Url::parse("https://hr.example.com").unwrap()
    }

    // --- PKCE -------------------------------------------------------------

    #[test]
    fn pkce_matches_the_rfc7636_test_vector() {
        // RFC 7636 Appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn pkce_challenges_are_url_safe_and_unpadded() {
        let c = pkce_challenge(&random_b64(32));
        assert!(!c.contains('='));
        assert!(!c.contains('+'));
        assert!(!c.contains('/'));
    }

    #[test]
    fn nonce_hash_is_hex_sha256_and_not_the_nonce() {
        let n = random_b64(32);
        let h = hash_nonce(&n);
        assert_eq!(h.len(), 64);
        assert_ne!(h, n);
        assert_eq!(h, hash_nonce(&n));
        assert_ne!(h, hash_nonce(&random_b64(32)));
    }

    #[test]
    fn generated_verifiers_differ() {
        assert_ne!(random_b64(32), random_b64(32));
    }

    // --- return_to --------------------------------------------------------

    #[test]
    fn accepts_same_origin_relative_paths() {
        assert_eq!(validate_return_to(&base(), Some("/groups")), "/groups");
        assert_eq!(
            validate_return_to(&base(), Some("/users/abc")),
            "/users/abc"
        );
        assert_eq!(
            validate_return_to(&base(), Some("/settings?tab=pulsoid")),
            "/settings?tab=pulsoid"
        );
    }

    #[test]
    fn defaults_when_absent() {
        assert_eq!(validate_return_to(&base(), None), DEFAULT_RETURN_TO);
        assert_eq!(validate_return_to(&base(), Some("")), DEFAULT_RETURN_TO);
    }

    #[test]
    fn rejects_absolute_and_cross_origin_targets() {
        for candidate in [
            "https://evil.example/",
            "http://hr.example.com/x",
            "https://hr.example.com.evil.test/",
            "//evil.example",
            "//evil.example/path",
            "javascript:alert(1)",
            "data:text/html,x",
        ] {
            assert_eq!(
                validate_return_to(&base(), Some(candidate)),
                DEFAULT_RETURN_TO,
                "{candidate} must not be honoured"
            );
        }
    }

    #[test]
    fn rejects_backslashes_and_control_characters() {
        // Browsers normalise these inconsistently; a parser disagreement is
        // exactly what an open redirect needs.
        for candidate in [
            r"\\evil.example",
            r"/\evil.example",
            r"\/\/evil.example",
            "/path\nX",
            "/path\rX",
            "/path\tX",
            "/path\0X",
        ] {
            assert_eq!(
                validate_return_to(&base(), Some(candidate)),
                DEFAULT_RETURN_TO,
                "{candidate:?} must not be honoured"
            );
        }
    }

    #[test]
    fn rejects_paths_not_starting_with_a_slash() {
        for candidate in ["groups", "./groups", "../etc", "?x=1"] {
            assert_eq!(
                validate_return_to(&base(), Some(candidate)),
                DEFAULT_RETURN_TO,
                "{candidate} must not be honoured"
            );
        }
    }

    #[test]
    fn normalises_traversal_within_our_own_origin() {
        // Resolved against the base, so the result is still same-origin and is
        // returned as a plain path rather than the caller's raw text.
        let got = validate_return_to(&base(), Some("/a/../b"));
        assert!(got.starts_with('/'), "{got}");
        assert!(!got.contains(".."), "{got}");
    }

    #[test]
    fn works_for_a_loopback_development_origin() {
        let dev = url::Url::parse("http://localhost:3000").unwrap();
        assert_eq!(validate_return_to(&dev, Some("/me")), "/me");
        assert_eq!(
            validate_return_to(&dev, Some("http://localhost:3001/me")),
            DEFAULT_RETURN_TO
        );
    }

    // --- ticket -----------------------------------------------------------

    #[test]
    fn oauth_ticket_round_trips() {
        let t = DiscordOAuthTicket {
            code_verifier: "v".into(),
            nonce_hash: "h".into(),
            return_to: "/me".into(),
            timezone: Some("Asia/Tokyo".into()),
            created_at: 1,
        };
        let encoded = serde_json::to_string(&t).unwrap();
        assert_eq!(
            serde_json::from_str::<DiscordOAuthTicket>(&encoded).unwrap(),
            t
        );
    }

    #[test]
    fn oauth_ticket_tolerates_a_missing_timezone() {
        let t = DiscordOAuthTicket {
            code_verifier: "v".into(),
            nonce_hash: "h".into(),
            return_to: "/me".into(),
            timezone: None,
            created_at: 1,
        };
        let encoded = serde_json::to_string(&t).unwrap();
        assert!(serde_json::from_str::<DiscordOAuthTicket>(&encoded).is_ok());
    }
}
