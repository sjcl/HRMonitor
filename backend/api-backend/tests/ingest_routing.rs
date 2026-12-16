//! Router composition for the ingest endpoint.
//!
//! What is under test is *which guard covers which route*: browser routes keep
//! the Origin check, `/api/ingest/*` is exempt from it but requires a Bearer
//! ingest token and never falls back to cookies. Handlers are stubs; the real
//! ones are wired in `api_backend::run` through the same `compose_app`.
//!
//! Tests that need a token row run only when `DATABASE_URL` points at a
//! migrated database (they insert and clean up their own rows).

use std::sync::Arc;

use api_backend::compose_app;
use api_backend::handlers::ingest::{IngestTokenContext, generate_token};
use api_backend::ingest_token_cache::IngestTokenCache;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use axum::{Extension, Json, Router};
use common::auth::AuthenticatedUser;
use common::origin::OriginContext;
use http_body_util::BodyExt;
use tower::ServiceExt;

const ORIGIN: &str = "https://hr.example.test";
const INGEST: &str = "/api/ingest/heart-rates";
const BROWSER: &str = "/api/browser-action";

struct TestState {
    db: sqlx::PgPool,
    ingest_tokens: IngestTokenCache,
}

impl OriginContext for TestState {
    fn allowed_origin(&self) -> &str {
        ORIGIN
    }
}

impl IngestTokenContext for TestState {
    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }
    fn ingest_token_cache(&self) -> &IngestTokenCache {
        &self.ingest_tokens
    }
}

fn app(db: sqlx::PgPool) -> Router {
    app_with(Arc::new(TestState {
        db,
        ingest_tokens: IngestTokenCache::default(),
    }))
}

/// Same routes over a given state, for tests that look at the token cache
/// across several requests.
fn app_with(state: Arc<TestState>) -> Router {
    let browser = Router::new().route(BROWSER, post(|| async { "browser ok" }));
    let ingest =
        Router::new().route(
            INGEST,
            post(
                |Extension(user): Extension<AuthenticatedUser>,
                 Json(_): Json<serde_json::Value>| async move { user.id },
            ),
        );
    compose_app(state, browser, ingest)
}

/// A pool that never connects. Any test that reaches the database with it
/// fails loudly, which is the point: these requests must be decided before.
fn no_db() -> sqlx::PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .unwrap()
}

fn req(path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
}

async fn body_string(resp: axum::response::Response) -> String {
    String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn browser_post_without_origin_is_still_forbidden() {
    let resp = app(no_db())
        .oneshot(req(BROWSER).body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn browser_post_with_wrong_origin_is_forbidden() {
    let resp = app(no_db())
        .oneshot(
            req(BROWSER)
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn browser_post_with_origin_passes() {
    let resp = app(no_db())
        .oneshot(
            req(BROWSER)
                .header(header::ORIGIN, ORIGIN)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn ingest_without_origin_is_not_origin_checked_but_needs_a_token() {
    let resp = app(no_db())
        .oneshot(req(INGEST).body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    // 401, not 403: the Origin check does not apply here.
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn ingest_with_malformed_bearer_is_rejected_before_the_database() {
    for auth in ["Bearer nope", "Basic dXNlcjpwYXNz", "Bearer hrm_short"] {
        let resp = app(no_db())
            .oneshot(
                req(INGEST)
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{auth}");
        assert_eq!(
            resp.headers()[header::WWW_AUTHENTICATE],
            r#"Bearer error="invalid_token""#
        );
    }
}

#[tokio::test]
async fn ingest_ignores_session_cookies() {
    // Whatever the cookie holds, it is never read: no token, no entry.
    let resp = app(no_db())
        .oneshot(
            req(INGEST)
                .header(header::ORIGIN, ORIGIN)
                .header(
                    header::COOKIE,
                    "__Host-hrmonitor_session=eyJ.any.jwt; hrmonitor_session_dev=eyJ.any.jwt",
                )
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// --- database-backed ------------------------------------------------------

async fn db() -> Option<sqlx::PgPool> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(u) if !u.trim().is_empty() => u,
        _ => {
            eprintln!(
                "SKIP: DATABASE_URL is not set. Point it at a migrated database to \
                 run the token lookup tests."
            );
            return None;
        }
    };
    Some(
        sqlx::PgPool::connect(&url)
            .await
            .expect("DATABASE_URL is set but unreachable"),
    )
}

struct Fixture {
    db: sqlx::PgPool,
    user_id: String,
}

impl Fixture {
    async fn new(db: sqlx::PgPool) -> Self {
        let user_id: String = sqlx::query_scalar(
            "INSERT INTO users (display_name) VALUES ('ingest routing test') RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        Self { db, user_id }
    }

    /// Insert a token. `expires_in_secs` may be negative (already expired).
    async fn token(&self, expires_in_secs: Option<i64>, revoked: bool) -> (String, String) {
        let t = generate_token();
        let id: String = sqlx::query_scalar(
            "INSERT INTO ingest_tokens (user_id, name, token_prefix, token_hash, expires_at, revoked_at)
             VALUES ($1, 'test', $2, $3,
                     now() + make_interval(secs => $4::FLOAT8),
                     CASE WHEN $5 THEN now() END)
             RETURNING id",
        )
        .bind(&self.user_id)
        .bind(&t.prefix)
        .bind(&t.hash)
        .bind(expires_in_secs.map(|s| s as f64))
        .bind(revoked)
        .fetch_one(&self.db)
        .await
        .unwrap();
        (id, t.token)
    }

    async fn cleanup(self) {
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(&self.user_id)
            .execute(&self.db)
            .await
            .unwrap();
    }
}

async fn post_with(db: &sqlx::PgPool, token: &str, body: Body) -> axum::response::Response {
    app(db.clone())
        .oneshot(
            req(INGEST)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn valid_token_without_origin_reaches_the_handler_as_its_owner() {
    let Some(db) = db().await else { return };
    let fx = Fixture::new(db.clone()).await;
    let (id, token) = fx.token(None, false).await;

    let resp = post_with(&db, &token, Body::from(r#"{"samples":[]}"#)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(body_string(resp).await, fx.user_id);

    let used: Option<i64> = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM last_used_at)::BIGINT FROM ingest_tokens WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(used.is_some(), "last_used_at should be set on first use");

    fx.cleanup().await;
}

#[tokio::test]
async fn revoked_expired_and_unknown_tokens_are_unauthorized() {
    let Some(db) = db().await else { return };
    let fx = Fixture::new(db.clone()).await;
    let (_, revoked) = fx.token(None, true).await;
    let (_, expired) = fx.token(Some(-1), false).await;
    let unknown = generate_token().token;

    for token in [revoked, expired, unknown] {
        let resp = post_with(&db, &token, Body::from(r#"{"samples":[]}"#)).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    fx.cleanup().await;
}

#[tokio::test]
async fn oversized_body_is_rejected() {
    let Some(db) = db().await else { return };
    let fx = Fixture::new(db.clone()).await;
    let (_, token) = fx.token(None, false).await;

    let big = format!(
        r#"{{"pad":"{}"}}"#,
        "x".repeat(api_backend::INGEST_BODY_LIMIT)
    );
    let resp = post_with(&db, &token, Body::from(big)).await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    fx.cleanup().await;
}

fn post_req(token: &str) -> axum::http::Request<Body> {
    req(INGEST)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(r#"{"samples":[]}"#))
        .unwrap()
}

#[tokio::test]
async fn a_cached_token_needs_no_database() {
    let Some(db) = db().await else { return };
    let fx = Fixture::new(db.clone()).await;
    let (_, token) = fx.token(None, false).await;

    // A pool of its own, so closing it cannot disturb the fixture.
    let url = std::env::var("DATABASE_URL").unwrap();
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let state = Arc::new(TestState {
        db: pool.clone(),
        ingest_tokens: IngestTokenCache::default(),
    });
    let app = app_with(state);

    let first = app.clone().oneshot(post_req(&token)).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);

    // Any query now fails; the next request must not make one.
    pool.close().await;
    let second = app.clone().oneshot(post_req(&token)).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(body_string(second).await, fx.user_id);

    fx.cleanup().await;
}

#[tokio::test]
async fn revocation_through_this_process_is_immediate_and_elsewhere_bounded_by_the_ttl() {
    let Some(db) = db().await else { return };
    let fx = Fixture::new(db.clone()).await;
    let (id, token) = fx.token(None, false).await;
    let state = Arc::new(TestState {
        db: db.clone(),
        ingest_tokens: IngestTokenCache::default(),
    });
    let app = app_with(state.clone());

    let ok = app.clone().oneshot(post_req(&token)).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    // Revoked by another instance: this one has not heard of it yet and keeps
    // serving from its cache, at most for INGEST_TOKEN_CACHE_TTL.
    sqlx::query("UPDATE ingest_tokens SET revoked_at = now() WHERE id = $1")
        .bind(&id)
        .execute(&db)
        .await
        .unwrap();
    let still = app.clone().oneshot(post_req(&token)).await.unwrap();
    assert_eq!(still.status(), StatusCode::OK);

    // What revoke_ingest_token does after its UPDATE: refused at once.
    state.ingest_tokens.invalidate(&id);
    let refused = app.clone().oneshot(post_req(&token)).await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

    fx.cleanup().await;
}
