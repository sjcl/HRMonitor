//! Heart-rate ingest for self-hosted clients, and management of their tokens.
//!
//! Two very different callers meet here:
//!
//! * `POST /api/ingest/heart-rates` is called by a program (a phone app, a
//!   script next to a BLE strap), never by a browser. It authenticates with
//!   `Authorization: Bearer hrm_...` **only** — [`require_ingest_token`] never
//!   reads a cookie, so a browser that happens to hold a session cannot be made
//!   to submit data cross-site, and that is why this route sits outside the
//!   Origin check (see `crate::compose_app`).
//! * `/api/users/me/ingest-tokens` is the browser-side CRUD for those tokens,
//!   behind the usual cookie auth and Origin check.
//!
//! Tokens are `hrm_` + base64url(32 CSPRNG bytes). Only the SHA-256 hex digest
//! is stored: the secret has 256 bits of entropy, so a slow or keyed hash would
//! add nothing, and an unkeyed one survives rotation of every other key.

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use common::auth::AuthenticatedUser;
use common::error::AppError;
use common::ingest::{HeartRateSample, LatestOutcome, RecordOutcome, record_samples};
use common::time::{micros_to_secs, unix_now_micros, unix_now_secs};

use crate::AppState;
use crate::ingest_token_cache::{CachedToken, IngestTokenCache, LAST_USED_BUMP_INTERVAL, Lookup};

/// Every token starts with this, so a leaked one is recognisable (secret
/// scanners, logs) and a cookie or JWT can never be mistaken for one.
pub const TOKEN_PREFIX: &str = "hrm_";
const SECRET_BYTES: usize = 32;
/// `hrm_` + 43 base64url characters.
const TOKEN_LEN: usize = TOKEN_PREFIX.len() + (SECRET_BYTES * 4).div_ceil(3);
/// Characters shown in the UI to tell tokens apart (`hrm_` + 8). 48 bits of a
/// 256-bit secret: identifying, not useful to an attacker.
const DISPLAY_PREFIX_LEN: usize = TOKEN_PREFIX.len() + 8;

pub const MAX_ACTIVE_TOKENS_PER_USER: i64 = 10;
pub const MAX_SAMPLES_PER_REQUEST: usize = 60;
pub const MIN_BPM: i32 = 20;
pub const MAX_BPM: i32 = 250;
/// Client clocks drift; a little future is tolerated, more is a bug.
pub const MAX_FUTURE_SKEW_SECS: i64 = 30;
/// Back-fill window. Also keeps every insert well clear of the 7-day
/// compression boundary of `heart_rate_records`.
pub const MAX_SAMPLE_AGE_SECS: i64 = 24 * 60 * 60;
const MAX_EXPIRES_IN_DAYS: i64 = 365;

/// Application state the token middleware needs. A trait, not `AppState`, so
/// the router composition can be tested without building a full `AppState`.
pub trait IngestTokenContext: Send + Sync + 'static {
    fn db(&self) -> &sqlx::PgPool;
    fn ingest_token_cache(&self) -> &IngestTokenCache;
}

impl IngestTokenContext for AppState {
    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }
    fn ingest_token_cache(&self) -> &IngestTokenCache {
        &self.ingest_tokens
    }
}

/// Which token authenticated the request. Inserted next to
/// [`AuthenticatedUser`] for logging.
#[derive(Debug, Clone)]
pub struct IngestTokenId(pub String);

/// A freshly generated token. `token` is returned to the user exactly once.
pub struct NewIngestToken {
    pub token: String,
    pub prefix: String,
    pub hash: String,
}

pub fn generate_token() -> NewIngestToken {
    let mut bytes = [0u8; SECRET_BYTES];
    rand::fill(&mut bytes);
    let token = format!("{TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
    debug_assert_eq!(token.len(), TOKEN_LEN);
    NewIngestToken {
        prefix: token[..DISPLAY_PREFIX_LEN].to_string(),
        hash: hash_token(&token),
        token,
    }
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Extract a well-formed ingest token from `Authorization: Bearer ...`.
///
/// Shape is checked before any database work, so garbage (a JWT, a cookie
/// value pasted by mistake, a scanner) is turned away for free.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    let secret = token.strip_prefix(TOKEN_PREFIX)?;
    let well_formed = token.len() == TOKEN_LEN
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    well_formed.then_some(token)
}

fn unauthorized(invalid_token: bool) -> Response {
    let challenge = if invalid_token {
        r#"Bearer error="invalid_token""#
    } else {
        "Bearer"
    };
    let mut resp = (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Invalid or missing ingest token" })),
    )
        .into_response();
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(challenge),
    );
    resp
}

/// Why [`require_ingest_token`] turned a request away. Becomes the `reason`
/// label of `ingest_auth_failures_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestAuthFailure {
    /// No `Authorization` header at all (misconfigured client).
    Missing,
    /// A header that is not a well-formed `hrm_` token, or a token we never
    /// issued (typo, wrong environment, guessing).
    Invalid,
    /// A token that exists but was revoked by its owner.
    Revoked,
    /// A token that exists but is past its `expires_at`.
    Expired,
}

impl IngestAuthFailure {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }
}

fn reject(failure: IngestAuthFailure) -> Response {
    metrics::counter!("ingest_auth_failures_total", "reason" => failure.as_label()).increment(1);
    // Same response for every reason: a caller learns nothing about whether a
    // guessed token ever existed.
    unauthorized(failure != IngestAuthFailure::Missing)
}

/// `(id, user_id, expires_at, seconds since last_used_at, revoked, expired)`.
type TokenRow = (String, String, Option<i64>, Option<i64>, bool, bool);

/// Authenticates a request by ingest token. Never reads cookies.
///
/// A token found valid is remembered in the process-local
/// [`IngestTokenCache`] for 30 s, so a client posting every few seconds
/// normally costs no query here at all (see `crate::ingest_token_cache` for
/// what that does and does not delay).
pub async fn require_ingest_token<S: IngestTokenContext>(
    State(state): State<Arc<S>>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer_token(req.headers()) else {
        let failure = if req.headers().contains_key(header::AUTHORIZATION) {
            IngestAuthFailure::Invalid
        } else {
            IngestAuthFailure::Missing
        };
        return reject(failure);
    };

    let token_hash = hash_token(token);
    let cache = state.ingest_token_cache();

    let (token_id, user_id) = match cache.get(&token_hash, unix_now_secs()) {
        Lookup::Hit {
            token,
            bump_last_used,
        } => {
            if bump_last_used {
                touch_last_used(state.db(), &token.token_id).await;
            }
            (token.token_id, token.user_id)
        }
        Lookup::Miss { generation } => {
            // Revoked and expired rows are fetched too (instead of filtered
            // out in SQL) only so the failure metric can tell them apart from
            // unknown tokens.
            let row: Result<Option<TokenRow>, sqlx::Error> = sqlx::query_as(
                "SELECT id, user_id,
                        EXTRACT(EPOCH FROM expires_at)::BIGINT AS expires_at,
                        EXTRACT(EPOCH FROM now() - last_used_at)::BIGINT AS last_used_age,
                        revoked_at IS NOT NULL AS revoked,
                        (expires_at IS NOT NULL AND expires_at <= now()) AS expired
                 FROM ingest_tokens
                 WHERE token_hash = $1",
            )
            .bind(&token_hash)
            .fetch_optional(state.db())
            .await;

            let (id, user_id, expires_at, last_used_age) = match row {
                Ok(Some((_, _, _, _, true, _))) => return reject(IngestAuthFailure::Revoked),
                Ok(Some((_, _, _, _, _, true))) => return reject(IngestAuthFailure::Expired),
                Ok(Some((id, user_id, expires_at, age, false, false))) => {
                    (id, user_id, expires_at, age)
                }
                Ok(None) => return reject(IngestAuthFailure::Invalid),
                Err(e) => return AppError::from(e).into_response(),
            };

            let last_used_age = match last_used_age {
                Some(age) if age < LAST_USED_BUMP_INTERVAL.as_secs() as i64 => Some(age),
                // Never used, or due: write it now.
                _ => {
                    touch_last_used(state.db(), &id).await;
                    Some(0)
                }
            };

            cache.insert(
                &token_hash,
                CachedToken {
                    token_id: id.clone(),
                    user_id: user_id.clone(),
                    expires_at,
                },
                generation,
                last_used_age.map(|s| Duration::from_secs(s.max(0) as u64)),
            );
            (id, user_id)
        }
    };

    req.extensions_mut()
        .insert(AuthenticatedUser { id: user_id });
    req.extensions_mut().insert(IngestTokenId(token_id));
    next.run(req).await
}

/// Throttled `last_used_at` write: a client posting every second would
/// otherwise turn every request into a write. The condition is in the UPDATE
/// itself, so concurrent requests and other api-backend instances do not all
/// write. Best-effort: a failure only leaves the "last used" display behind.
async fn touch_last_used(db: &sqlx::PgPool, token_id: &str) {
    if let Err(e) = sqlx::query(
        "UPDATE ingest_tokens SET last_used_at = now()
         WHERE id = $1
           AND (last_used_at IS NULL OR last_used_at < now() - INTERVAL '5 minutes')",
    )
    .bind(token_id)
    .execute(db)
    .await
    {
        tracing::warn!(token_id = %token_id, "Failed to update ingest token last_used_at: {e}");
    }
}

// --- POST /api/ingest/heart-rates -----------------------------------------

#[derive(Debug, Deserialize)]
pub struct IngestRequest {
    pub samples: Vec<IngestSample>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct IngestSample {
    pub bpm: i32,
    /// Unix seconds. Omitted means "now".
    pub recorded_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct IngestResponse {
    pub accepted: usize,
}

/// Validate a request's samples against `now` (unix seconds). All-or-nothing:
/// one bad sample rejects the batch, so a client never has to work out which
/// part of a request was stored.
pub fn validate_samples(
    samples: &[IngestSample],
    now: i64,
) -> Result<Vec<HeartRateSample>, AppError> {
    if samples.is_empty() || samples.len() > MAX_SAMPLES_PER_REQUEST {
        return Err(AppError::BadRequest(format!(
            "samples must contain between 1 and {MAX_SAMPLES_PER_REQUEST} entries"
        )));
    }
    samples
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if !(MIN_BPM..=MAX_BPM).contains(&s.bpm) {
                return Err(AppError::BadRequest(format!(
                    "samples[{i}].bpm must be between {MIN_BPM} and {MAX_BPM}"
                )));
            }
            let recorded_at = s.recorded_at.unwrap_or(now);
            if recorded_at > now + MAX_FUTURE_SKEW_SECS {
                return Err(AppError::BadRequest(format!(
                    "samples[{i}].recorded_at is more than {MAX_FUTURE_SKEW_SECS}s in the future"
                )));
            }
            if recorded_at < now - MAX_SAMPLE_AGE_SECS {
                return Err(AppError::BadRequest(format!(
                    "samples[{i}].recorded_at is more than {MAX_SAMPLE_AGE_SECS}s in the past"
                )));
            }
            Ok(HeartRateSample {
                bpm: s.bpm,
                recorded_at,
            })
        })
        .collect()
}

/// `outcome` label of `ingest_samples_total` for one batch.
///
/// * `accepted` — stored, and the newest sample became the live value.
/// * `stale` / `superseded` — stored as history only (too old for live, or a
///   newer reading is already live). Normal for back-filling clients.
/// * `cache_degraded` — stored and published live, but the Redis live-value
///   write failed or timed out (the cache is best-effort).
/// * `db_error` — nothing stored.
pub fn ingest_outcome_label(result: &Result<RecordOutcome, sqlx::Error>) -> &'static str {
    match result {
        Ok(RecordOutcome {
            latest: LatestOutcome::Updated,
            ..
        }) => "accepted",
        Ok(RecordOutcome {
            latest: LatestOutcome::Degraded,
            ..
        }) => "cache_degraded",
        Ok(RecordOutcome {
            latest: LatestOutcome::Stale,
            ..
        }) => "stale",
        Ok(RecordOutcome {
            latest: LatestOutcome::Superseded,
            ..
        }) => "superseded",
        // Unreachable after validation (batches are never empty); kept total.
        Ok(RecordOutcome {
            latest: LatestOutcome::Empty,
            ..
        }) => "empty",
        Err(_) => "db_error",
    }
}

/// Turn a JSON extractor rejection into the API's `{ "error": ... }` shape,
/// keeping its status (400 / 413 / 415 / 422).
fn json_rejection(rejection: JsonRejection) -> Response {
    (
        rejection.status(),
        Json(json!({ "error": rejection.body_text() })),
    )
        .into_response()
}

pub async fn ingest_heart_rates(
    State(state): State<Arc<AppState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Extension(IngestTokenId(_)): Extension<IngestTokenId>,
    body: Result<Json<IngestRequest>, JsonRejection>,
) -> Result<Response, AppError> {
    let Json(body) = match body {
        Ok(b) => b,
        Err(rejection) => return Ok(json_rejection(rejection)),
    };

    // One receive time for the whole request (microseconds): the version of
    // every row it writes. Validation works in whole seconds of the same instant.
    let received_at_us = unix_now_micros();
    let samples = validate_samples(&body.samples, micros_to_secs(received_at_us))?;

    let mut redis = state.redis.clone();
    let result = record_samples(
        &state.db,
        &state.nats,
        &mut redis,
        &auth_user.id,
        &samples,
        received_at_us,
    )
    .await;
    metrics::counter!(
        "ingest_samples_total",
        "source" => "http",
        "outcome" => ingest_outcome_label(&result),
    )
    .increment(samples.len() as u64);

    // A Redis failure is not an error here: history is stored and the sample
    // was published live (`record_live` logs it); only the cache is behind,
    // and a retry would not help it.
    if let Err(e) = result {
        return Err(e.into());
    }

    Ok(Json(IngestResponse {
        accepted: samples.len(),
    })
    .into_response())
}

// --- /api/users/me/ingest-tokens ------------------------------------------

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct IngestTokenItem {
    pub id: String,
    pub name: String,
    pub token_prefix: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateIngestTokenRequest {
    pub name: String,
    /// Omitted or null: never expires.
    pub expires_in_days: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct CreateIngestTokenResponse {
    #[serde(flatten)]
    pub item: IngestTokenItem,
    /// The raw token. Returned here and nowhere else, ever.
    pub token: String,
}

/// Active (not revoked) tokens, expired ones included so the user can see and
/// remove them.
pub async fn list_ingest_tokens(
    State(state): State<Arc<AppState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
) -> Result<Json<Vec<IngestTokenItem>>, AppError> {
    let items: Vec<IngestTokenItem> = sqlx::query_as(
        "SELECT id, name, token_prefix,
                EXTRACT(EPOCH FROM created_at)::BIGINT AS created_at,
                EXTRACT(EPOCH FROM last_used_at)::BIGINT AS last_used_at,
                EXTRACT(EPOCH FROM expires_at)::BIGINT AS expires_at
         FROM ingest_tokens
         WHERE user_id = $1 AND revoked_at IS NULL
         ORDER BY created_at DESC",
    )
    .bind(&auth_user.id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(items))
}

pub async fn create_ingest_token(
    State(state): State<Arc<AppState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Json(body): Json<CreateIngestTokenRequest>,
) -> Result<Json<CreateIngestTokenResponse>, AppError> {
    let name = crate::validation::validate_required_name(&body.name, "name")?;
    if let Some(days) = body.expires_in_days {
        crate::validation::validate_range(days, 1, MAX_EXPIRES_IN_DAYS, "expires_in_days")?;
    }

    let new = generate_token();
    let mut tx = state.db.begin().await?;

    // Serialises concurrent creates by the same user so the cap below cannot
    // be overshot. NO KEY UPDATE does not conflict with the FK check of the
    // INSERT that follows.
    let user_exists: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(&auth_user.id)
            .fetch_optional(&mut *tx)
            .await?;
    if user_exists.is_none() {
        return Err(AppError::Unauthorized("User not found".into()));
    }

    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ingest_tokens
         WHERE user_id = $1
           AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > now())",
    )
    .bind(&auth_user.id)
    .fetch_one(&mut *tx)
    .await?;
    if active >= MAX_ACTIVE_TOKENS_PER_USER {
        return Err(AppError::Conflict(format!(
            "You can have at most {MAX_ACTIVE_TOKENS_PER_USER} active ingest tokens. \
             Revoke one first."
        )));
    }

    let item: IngestTokenItem = sqlx::query_as(
        "INSERT INTO ingest_tokens (user_id, name, token_prefix, token_hash, expires_at)
         VALUES ($1, $2, $3, $4,
                 CASE WHEN $5::INT IS NULL THEN NULL
                      ELSE now() + make_interval(days => $5::INT) END)
         RETURNING id, name, token_prefix,
                   EXTRACT(EPOCH FROM created_at)::BIGINT AS created_at,
                   EXTRACT(EPOCH FROM last_used_at)::BIGINT AS last_used_at,
                   EXTRACT(EPOCH FROM expires_at)::BIGINT AS expires_at",
    )
    .bind(&auth_user.id)
    .bind(&name)
    .bind(&new.prefix)
    .bind(&new.hash)
    .bind(body.expires_in_days.map(|d| d as i32))
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    tracing::info!(user_id = %auth_user.id, token_id = %item.id, "Ingest token created");
    Ok(Json(CreateIngestTokenResponse {
        item,
        token: new.token,
    }))
}

pub async fn revoke_ingest_token(
    State(state): State<Arc<AppState>>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Path(token_id): Path<String>,
) -> Result<StatusCode, AppError> {
    let result = sqlx::query(
        "UPDATE ingest_tokens SET revoked_at = now()
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(&token_id)
    .bind(&auth_user.id)
    .execute(&state.db)
    .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound("Ingest token not found".into()));
    }
    // Committed (autocommit), so this process stops accepting it now. Other
    // api-backend instances notice within the cache TTL (30 s).
    state.ingest_tokens.invalidate(&token_id);
    tracing::info!(user_id = %auth_user.id, token_id = %token_id, "Ingest token revoked");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn sample(bpm: i32, recorded_at: Option<i64>) -> IngestSample {
        IngestSample { bpm, recorded_at }
    }

    fn headers(auth: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, auth.parse().unwrap());
        h
    }

    #[test]
    fn generated_tokens_are_well_formed_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a.token, b.token);
        assert_eq!(a.token.len(), TOKEN_LEN);
        assert!(a.token.starts_with(TOKEN_PREFIX));
        assert!(a.token.starts_with(&a.prefix));
        assert_eq!(a.prefix.len(), DISPLAY_PREFIX_LEN);
        assert_eq!(a.hash, hash_token(&a.token));
        assert_eq!(a.hash.len(), 64);
        let bearer = format!("Bearer {}", a.token);
        assert_eq!(bearer_token(&headers(&bearer)), Some(a.token.as_str()));
    }

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        let t = generate_token().token;
        assert!(bearer_token(&headers(&format!("bearer {t}"))).is_some());
        assert!(bearer_token(&headers(&format!("BEARER {t}"))).is_some());
    }

    #[test]
    fn malformed_authorization_is_rejected_without_a_lookup() {
        let t = generate_token().token;
        assert_eq!(bearer_token(&HeaderMap::new()), None);
        assert_eq!(bearer_token(&headers(&format!("Basic {t}"))), None);
        assert_eq!(bearer_token(&headers(&t)), None);
        assert_eq!(bearer_token(&headers("Bearer hrm_short")), None);
        assert_eq!(
            bearer_token(&headers("Bearer eyJhbGciOiJFZERTQSJ9.e30.sig")),
            None
        );
        // Right length, wrong alphabet.
        let plus = format!("Bearer hrm_{}", "+".repeat(TOKEN_LEN - TOKEN_PREFIX.len()));
        assert_eq!(bearer_token(&headers(&plus)), None);
        let other_prefix = format!("Bearer xyz_{}", &t[TOKEN_PREFIX.len()..]);
        assert_eq!(bearer_token(&headers(&other_prefix)), None);
    }

    #[test]
    fn accepts_a_valid_batch_and_defaults_recorded_at_to_now() {
        let out = validate_samples(&[sample(60, Some(NOW - 10)), sample(61, None)], NOW).unwrap();
        assert_eq!(
            out,
            vec![
                HeartRateSample {
                    bpm: 60,
                    recorded_at: NOW - 10
                },
                HeartRateSample {
                    bpm: 61,
                    recorded_at: NOW
                },
            ]
        );
    }

    #[test]
    fn batch_size_is_bounded() {
        assert!(validate_samples(&[], NOW).is_err());
        let max = vec![sample(60, None); MAX_SAMPLES_PER_REQUEST];
        assert!(validate_samples(&max, NOW).is_ok());
        let over = vec![sample(60, None); MAX_SAMPLES_PER_REQUEST + 1];
        assert!(validate_samples(&over, NOW).is_err());
    }

    #[test]
    fn bpm_bounds_are_inclusive() {
        assert!(validate_samples(&[sample(MIN_BPM, None)], NOW).is_ok());
        assert!(validate_samples(&[sample(MAX_BPM, None)], NOW).is_ok());
        assert!(validate_samples(&[sample(MIN_BPM - 1, None)], NOW).is_err());
        assert!(validate_samples(&[sample(MAX_BPM + 1, None)], NOW).is_err());
    }

    #[test]
    fn recorded_at_window_is_enforced() {
        let ok_future = sample(60, Some(NOW + MAX_FUTURE_SKEW_SECS));
        let bad_future = sample(60, Some(NOW + MAX_FUTURE_SKEW_SECS + 1));
        let ok_past = sample(60, Some(NOW - MAX_SAMPLE_AGE_SECS));
        let bad_past = sample(60, Some(NOW - MAX_SAMPLE_AGE_SECS - 1));
        assert!(validate_samples(&[ok_future], NOW).is_ok());
        assert!(validate_samples(&[ok_past], NOW).is_ok());
        assert!(validate_samples(&[bad_future], NOW).is_err());
        assert!(validate_samples(&[bad_past], NOW).is_err());
    }

    #[test]
    fn outcome_labels_cover_every_result() {
        let ok = |latest| {
            Ok(RecordOutcome {
                inserted: 1,
                latest,
            })
        };
        assert_eq!(
            ingest_outcome_label(&ok(LatestOutcome::Updated)),
            "accepted"
        );
        assert_eq!(ingest_outcome_label(&ok(LatestOutcome::Stale)), "stale");
        assert_eq!(
            ingest_outcome_label(&ok(LatestOutcome::Superseded)),
            "superseded"
        );
        assert_eq!(
            ingest_outcome_label(&ok(LatestOutcome::Degraded)),
            "cache_degraded"
        );
        assert_eq!(
            ingest_outcome_label(&Err(sqlx::Error::PoolTimedOut)),
            "db_error"
        );
    }

    #[test]
    fn auth_failure_labels_are_stable() {
        assert_eq!(IngestAuthFailure::Missing.as_label(), "missing");
        assert_eq!(IngestAuthFailure::Invalid.as_label(), "invalid");
        assert_eq!(IngestAuthFailure::Revoked.as_label(), "revoked");
        assert_eq!(IngestAuthFailure::Expired.as_label(), "expired");
    }

    #[test]
    fn one_bad_sample_rejects_the_whole_batch() {
        let batch = [sample(60, None), sample(300, None), sample(61, None)];
        match validate_samples(&batch, NOW) {
            Err(AppError::BadRequest(msg)) => assert!(msg.contains("samples[1]"), "{msg}"),
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }
}
