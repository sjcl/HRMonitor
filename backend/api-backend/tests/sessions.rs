//! Opaque sessions against a real Redis: the store itself (`common::session`)
//! and the HTTP surface that uses it (`require_auth`, logout, logout-all,
//! `/api/auth/session`), composed exactly as `api_backend::run` composes them.
//!
//! Skipped (with a message) when `REDIS_URL` is unset; required in CI. Every
//! test uses fresh random user ids, so runs cannot collide and the suite is
//! safe against a shared instance.

use std::sync::Arc;
use std::time::Duration;

use api_backend::compose_app;
use api_backend::handlers::auth;
use api_backend::handlers::ingest::IngestTokenContext;
use api_backend::ingest_token_cache::IngestTokenCache;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Extension, Router, middleware};
use common::auth::{AuthConfig, AuthContext, AuthenticatedUser};
use common::origin::OriginContext;
use common::redis_keys::{session_key, user_sessions_key};
use common::session::{
    self, MAX_SESSIONS_PER_USER, REVOCATION_CHANNEL, SESSION_TTL_SECS, SessionRevoked,
};
use common::time::unix_now_secs;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use redis::AsyncCommands;
use tower::ServiceExt;

const ORIGIN: &str = "https://hr.example.test";
const COOKIE: &str = "__Host-hrmonitor_session";

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn redis_url() -> Option<String> {
    match std::env::var("REDIS_URL") {
        Ok(u) if !u.trim().is_empty() => Some(u),
        _ => {
            // Skipping locally is a convenience; skipping in CI would quietly
            // turn this whole file into a no-op.
            assert!(
                std::env::var("CI").is_err(),
                "REDIS_URL must be set in CI: these tests are the only coverage of \
                 the session scripts and the 401/503 split"
            );
            eprintln!(
                "SKIP: REDIS_URL is not set. Run e.g. \
                 `REDIS_URL=redis://127.0.0.1:6379 cargo test`."
            );
            None
        }
    }
}

/// Eager, unlike production, so an unreachable Redis fails here loudly.
async fn manager(url: &str) -> redis::aio::ConnectionManager {
    let client = redis::Client::open(url).unwrap();
    redis::aio::ConnectionManager::new_with_config(client, common::redis_conn::manager_config())
        .await
        .expect("REDIS_URL is set but unreachable")
}

fn user() -> String {
    let mut b = [0u8; 8];
    rand::fill(&mut b);
    format!("test-user-{}", hex::encode(b))
}

struct TestState {
    db: sqlx::PgPool,
    ingest_tokens: IngestTokenCache,
    redis: redis::aio::ConnectionManager,
    auth_config: AuthConfig,
}

impl AuthContext for TestState {
    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }
    fn auth_config(&self) -> &AuthConfig {
        &self.auth_config
    }
    fn session_store(&self) -> &redis::aio::ConnectionManager {
        &self.redis
    }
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

/// The auth routes wired as in `api_backend::run`, plus a protected stub that
/// echoes the caller. The pool never connects: nothing here may need it.
fn app(redis: redis::aio::ConnectionManager) -> Router {
    let state = Arc::new(TestState {
        db: sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap(),
        ingest_tokens: IngestTokenCache::default(),
        redis,
        auth_config: AuthConfig::resolve(false, &url::Url::parse(ORIGIN).unwrap()).unwrap(),
    });
    let public = Router::new().route("/api/auth/session", get(auth::session::<TestState>));
    let actions = Router::new().route("/api/auth/logout", post(auth::logout::<TestState>));
    let protected = Router::new()
        .route("/api/auth/logout-all", post(auth::logout_all::<TestState>))
        .route(
            "/api/whoami",
            get(|Extension(u): Extension<AuthenticatedUser>| async move { u.id }),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            common::auth::require_auth::<TestState>,
        ));
    let browser = Router::new().merge(public).merge(actions).merge(protected);
    compose_app(state, browser, Router::new())
}

fn get_req(path: &str, token: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method("GET").uri(path);
    if let Some(t) = token {
        b = b.header(header::COOKIE, format!("{COOKIE}={t}"));
    }
    b.body(Body::empty()).unwrap()
}

fn post_req(path: &str, token: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::ORIGIN, ORIGIN);
    if let Some(t) = token {
        b = b.header(header::COOKIE, format!("{COOKIE}={t}"));
    }
    b.body(Body::empty()).unwrap()
}

struct Resp {
    status: StatusCode,
    set_cookies: Vec<String>,
    clear_site_data: Option<String>,
    body: String,
}

async fn send(app: &Router, req: Request<Body>) -> Resp {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let set_cookies = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    let clear_site_data = resp
        .headers()
        .get("clear-site-data")
        .map(|v| v.to_str().unwrap().to_string());
    let body = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    Resp {
        status,
        set_cookies,
        clear_site_data,
        body,
    }
}

impl Resp {
    fn clears(&self, name: &str) -> bool {
        self.set_cookies
            .iter()
            .any(|c| c.starts_with(&format!("{name}=;")) && c.contains("Max-Age=0"))
    }
    fn touches(&self, name: &str) -> bool {
        self.set_cookies
            .iter()
            .any(|c| c.starts_with(&format!("{name}=")))
    }
}

/// A TCP proxy to Redis that can be cut and restored, standing in for a Redis
/// outage that only the service under test sees.
struct Proxy {
    target: String,
    port: u16,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Proxy {
    async fn start(redis_url: &str) -> Self {
        let url = url::Url::parse(redis_url).unwrap();
        let target = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap_or(6379));
        let mut p = Self {
            target,
            port: 0,
            task: None,
        };
        p.restore().await;
        p
    }

    /// The Redis URL to give the service: same as the real one, via the proxy.
    fn url(&self, redis_url: &str) -> String {
        let mut url = url::Url::parse(redis_url).unwrap();
        url.set_host(Some("127.0.0.1")).unwrap();
        url.set_port(Some(self.port)).unwrap();
        url.to_string()
    }

    /// Refuse new connections and kill the existing ones.
    fn cut(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }

    /// Listen again, on the same port.
    async fn restore(&mut self) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.port))
            .await
            .unwrap();
        self.port = listener.local_addr().unwrap().port();
        let target = self.target.clone();
        self.task = Some(tokio::spawn(async move {
            // Dropped (and every connection aborted) when this task is.
            let mut conns = tokio::task::JoinSet::new();
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    return;
                };
                let target = target.clone();
                conns.spawn(async move {
                    if let Ok(mut out) = tokio::net::TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
                    }
                });
            }
        }));
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.cut();
    }
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_created_session_validates_and_belongs_to_its_user() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let u = user();
    let now = unix_now_secs();
    let s = session::create(&mut r, &u, now).await.unwrap();

    let id = session::parse_token(&s.token).expect("issued tokens are well formed");
    assert_eq!(id, s.session.id);
    let found = session::lookup(&mut r, &id, now).await.unwrap().unwrap();
    assert_eq!(found.user_id, u);
    assert_eq!(found.expires_at, now + SESSION_TTL_SECS);
    assert_eq!(found, s.session);
}

#[tokio::test]
async fn tokens_are_unique() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let u = user();
    let now = unix_now_secs();
    let mut tokens = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    for _ in 0..200 {
        let s = session::create(&mut r, &u, now).await.unwrap();
        assert!(tokens.insert(s.token));
        assert!(ids.insert(s.session.id.as_str().to_string()));
    }
    // Far past the cap, so only the newest are still indexed.
    let n: u64 = r.zcard(user_sessions_key(&u)).await.unwrap();
    assert_eq!(n as usize, MAX_SESSIONS_PER_USER);
    session::revoke_all(&mut r, &u).await.unwrap();
}

#[tokio::test]
async fn redis_never_holds_the_token() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let u = user();
    let s = session::create(&mut r, &u, unix_now_secs()).await.unwrap();

    let record: std::collections::HashMap<String, String> =
        r.hgetall(session_key(s.session.id.as_str())).await.unwrap();
    assert_eq!(
        record
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        ["created_at", "expires_at", "user_id"].into()
    );
    let index: Vec<String> = r.zrange(user_sessions_key(&u), 0, -1).await.unwrap();
    let everything = format!(
        "{} {:?} {} {:?}",
        session_key(s.session.id.as_str()),
        record,
        user_sessions_key(&u),
        index
    );
    assert!(!everything.contains(&s.token), "{everything}");
    // The stored id is the SHA-256 of the token's bytes.
    use sha2::Digest;
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, &s.token)
        .unwrap();
    assert_eq!(
        s.session.id.as_str(),
        hex::encode(sha2::Sha256::digest(bytes))
    );
}

#[tokio::test]
async fn unknown_sessions_are_not_found() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let (_, id) = session::generate_token();
    assert!(
        session::lookup(&mut r, &id, unix_now_secs())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn expiry_is_enforced_at_the_boundary_and_by_redis() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let now = unix_now_secs();
    let s = session::create(&mut r, &user(), now).await.unwrap();
    let exp = s.session.expires_at;

    // By the stored `expires_at`, whatever Redis' TTL is doing.
    assert!(
        session::lookup(&mut r, &s.session.id, exp - 1)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        session::lookup(&mut r, &s.session.id, exp)
            .await
            .unwrap()
            .is_none()
    );

    // And by Redis: the key expires at the same instant.
    let ttl: i64 = r.ttl(session_key(s.session.id.as_str())).await.unwrap();
    assert!(
        (SESSION_TTL_SECS - 5..=SESSION_TTL_SECS).contains(&ttl),
        "{ttl}"
    );
    let at: i64 = redis::cmd("EXPIRETIME")
        .arg(session_key(s.session.id.as_str()))
        .query_async(&mut r)
        .await
        .unwrap();
    assert_eq!(at, exp);
}

#[tokio::test]
async fn a_revoked_session_stays_revoked_and_revoking_is_idempotent() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let u = user();
    let now = unix_now_secs();
    let s = session::create(&mut r, &u, now).await.unwrap();

    assert_eq!(
        session::revoke(&mut r, &s.session.id, now).await.unwrap(),
        Some(u.clone())
    );
    assert!(
        session::lookup(&mut r, &s.session.id, now)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        session::revoke(&mut r, &s.session.id, now).await.unwrap(),
        None
    );
    let indexed: Option<f64> = r
        .zscore(user_sessions_key(&u), s.session.id.as_str())
        .await
        .unwrap();
    assert!(indexed.is_none(), "revoked sessions leave the user index");
}

#[tokio::test]
async fn one_user_on_several_devices() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let u = user();
    let now = unix_now_secs();
    let phone = session::create(&mut r, &u, now).await.unwrap();
    let laptop = session::create(&mut r, &u, now).await.unwrap();

    for s in [&phone, &laptop] {
        assert!(
            session::lookup(&mut r, &s.session.id, now)
                .await
                .unwrap()
                .is_some()
        );
    }
    // Logging out the phone leaves the laptop signed in.
    session::revoke(&mut r, &phone.session.id, now)
        .await
        .unwrap();
    assert!(
        session::lookup(&mut r, &phone.session.id, now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        session::lookup(&mut r, &laptop.session.id, now)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn revoke_all_ends_every_session_of_one_user_only() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let (u, other) = (user(), user());
    let now = unix_now_secs();
    let mine: Vec<_> = futures_util::future::join_all((0..3).map(|_| {
        let mut r = r.clone();
        let u = u.clone();
        async move { session::create(&mut r, &u, now).await.unwrap() }
    }))
    .await;
    let theirs = session::create(&mut r, &other, now).await.unwrap();

    assert_eq!(session::revoke_all(&mut r, &u).await.unwrap(), 3);
    for s in &mine {
        assert!(
            session::lookup(&mut r, &s.session.id, now)
                .await
                .unwrap()
                .is_none()
        );
    }
    let exists: bool = r.exists(user_sessions_key(&u)).await.unwrap();
    assert!(!exists);
    assert!(
        session::lookup(&mut r, &theirs.session.id, now)
            .await
            .unwrap()
            .is_some()
    );
    // Nothing left to end: still fine.
    assert_eq!(session::revoke_all(&mut r, &u).await.unwrap(), 0);
}

#[tokio::test]
async fn logins_racing_a_logout_everywhere_leave_no_untracked_session() {
    let Some(url) = redis_url() else { return };
    let r = manager(&url).await;
    let u = user();
    let now = unix_now_secs();

    let creates = (0..50).map(|_| {
        let mut r = r.clone();
        let u = u.clone();
        tokio::spawn(async move { session::create(&mut r, &u, now).await.unwrap() })
    });
    let revokes = (0..5).map(|_| {
        let mut r = r.clone();
        let u = u.clone();
        tokio::spawn(async move { session::revoke_all(&mut r, &u).await.unwrap() })
    });
    let creates: Vec<_> = creates.collect();
    let revokes: Vec<_> = revokes.collect();
    let mut created = Vec::new();
    for c in creates {
        created.push(c.await.unwrap());
    }
    for v in revokes {
        v.await.unwrap();
    }

    // Every session that survived the race is indexed, so a later
    // "log out everywhere" reaches it...
    let mut r = r.clone();
    let index: std::collections::HashSet<String> = r
        .zrange::<_, Vec<String>>(user_sessions_key(&u), 0, -1)
        .await
        .unwrap()
        .into_iter()
        .collect();
    for s in &created {
        let live = session::lookup(&mut r, &s.session.id, now)
            .await
            .unwrap()
            .is_some();
        assert_eq!(live, index.contains(s.session.id.as_str()));
    }
    // ...and does.
    session::revoke_all(&mut r, &u).await.unwrap();
    for s in &created {
        assert!(
            session::lookup(&mut r, &s.session.id, now)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn expired_entries_are_trimmed_from_the_user_index() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let u = user();
    let now = unix_now_secs();
    let first = session::create(&mut r, &u, now).await.unwrap();
    // Two sessions that expired long ago (created over 30 days back). Redis
    // drops their keys at once; their index entries stay for now.
    for _ in 0..2 {
        session::create(&mut r, &u, now - SESSION_TTL_SECS - 60)
            .await
            .unwrap();
    }
    let indexed: u64 = r.zcard(user_sessions_key(&u)).await.unwrap();
    assert_eq!(indexed, 3);

    // The next write for this user trims them.
    let second = session::create(&mut r, &u, now + 1).await.unwrap();
    let index: std::collections::HashSet<String> = r
        .zrange::<_, Vec<String>>(user_sessions_key(&u), 0, -1)
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        index,
        [first.session.id.as_str(), second.session.id.as_str()]
            .map(str::to_string)
            .into()
    );
    // The index expires with its latest member, so an idle user's index does
    // not linger either.
    let at: i64 = redis::cmd("EXPIRETIME")
        .arg(user_sessions_key(&u))
        .query_async(&mut r)
        .await
        .unwrap();
    assert_eq!(at, second.session.expires_at);
    session::revoke_all(&mut r, &u).await.unwrap();
}

#[tokio::test]
async fn revocations_are_published_with_the_ids_they_ended() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let mut sub = redis::Client::open(url.as_str())
        .unwrap()
        .get_async_pubsub()
        .await
        .unwrap();
    sub.subscribe(REVOCATION_CHANNEL).await.unwrap();
    let mut events = sub.into_on_message();

    let u = user();
    let now = unix_now_secs();
    let a = session::create(&mut r, &u, now).await.unwrap();
    let b = session::create(&mut r, &u, now).await.unwrap();

    let mut next_for_u = async || loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
            .unwrap();
        let ev: SessionRevoked = serde_json::from_slice(msg.get_payload_bytes()).unwrap();
        if ev.user_id == u {
            return ev;
        }
    };

    session::revoke(&mut r, &a.session.id, now).await.unwrap();
    let ev = next_for_u().await;
    assert_eq!(ev.sessions, vec![a.session.id.as_str().to_string()]);
    assert!(ev.covers(&a.session));
    assert!(!ev.covers(&b.session));

    session::revoke_all(&mut r, &u).await.unwrap();
    let ev = next_for_u().await;
    assert_eq!(ev.sessions, vec![b.session.id.as_str().to_string()]);
}

#[tokio::test]
async fn a_login_past_the_cap_ends_the_oldest_sessions() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let mut sub = redis::Client::open(url.as_str())
        .unwrap()
        .get_async_pubsub()
        .await
        .unwrap();
    sub.subscribe(REVOCATION_CHANNEL).await.unwrap();
    let mut events = sub.into_on_message();

    let u = user();
    let base = unix_now_secs();
    let mut created = Vec::new();
    // One second apart, so "oldest" is well defined.
    for i in 0..(MAX_SESSIONS_PER_USER as i64 + 3) {
        created.push(session::create(&mut r, &u, base + i).await.unwrap());
    }
    let now = base + MAX_SESSIONS_PER_USER as i64 + 3;

    let idx: u64 = r.zcard(user_sessions_key(&u)).await.unwrap();
    assert_eq!(idx as usize, MAX_SESSIONS_PER_USER);
    let (evicted, kept) = created.split_at(3);
    for s in evicted {
        assert!(
            session::lookup(&mut r, &s.session.id, now)
                .await
                .unwrap()
                .is_none()
        );
    }
    for s in kept {
        assert!(
            session::lookup(&mut r, &s.session.id, now)
                .await
                .unwrap()
                .is_some()
        );
    }

    // Each eviction is announced, so the evicted devices' sockets close too.
    let mut announced = Vec::new();
    while announced.len() < 3 {
        let msg = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
            .unwrap();
        let ev: SessionRevoked = serde_json::from_slice(msg.get_payload_bytes()).unwrap();
        if ev.user_id == u {
            announced.extend(ev.sessions);
        }
    }
    let expected: Vec<String> = evicted
        .iter()
        .map(|s| s.session.id.as_str().to_string())
        .collect();
    assert_eq!(announced, expected);
}

#[tokio::test]
async fn the_cap_never_evicts_the_login_that_triggered_it() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let u = user();
    // All in the same second: equal scores, so the index orders them by id,
    // and the new session may well sort first.
    let now = unix_now_secs();
    for _ in 0..(MAX_SESSIONS_PER_USER + 10) {
        let s = session::create(&mut r, &u, now).await.unwrap();
        assert!(
            session::lookup(&mut r, &s.session.id, now)
                .await
                .unwrap()
                .is_some(),
            "a fresh login was evicted by its own cap check"
        );
    }
    let idx: u64 = r.zcard(user_sessions_key(&u)).await.unwrap();
    assert_eq!(idx as usize, MAX_SESSIONS_PER_USER);
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn protected_routes_need_a_live_session() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let app = app(r.clone());

    assert_eq!(send(&app, get_req("/api/whoami", None)).await.status, 401);
    assert_eq!(
        send(&app, get_req("/api/whoami", Some("eyJ.old.jwt")))
            .await
            .status,
        401
    );
    let (unknown, _) = session::generate_token();
    assert_eq!(
        send(&app, get_req("/api/whoami", Some(&unknown)))
            .await
            .status,
        401
    );

    let u = user();
    let s = session::create(&mut r, &u, unix_now_secs()).await.unwrap();
    let ok = send(&app, get_req("/api/whoami", Some(&s.token))).await;
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body, u);
    // Middleware never sets or clears cookies.
    assert!(ok.set_cookies.is_empty());
}

#[tokio::test]
async fn session_probe_reports_validity_and_never_clears_the_session_cookie() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let app = app(r.clone());
    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();

    let ok = send(&app, get_req("/api/auth/session", Some(&s.token))).await;
    assert_eq!(ok.status, 200);
    let body: serde_json::Value = serde_json::from_str(&ok.body).unwrap();
    assert_eq!(body["authenticated"], true);
    assert_eq!(body["expires_at"], s.session.expires_at);
    assert!(!ok.touches(COOKIE));

    let (unknown, _) = session::generate_token();
    let gone = send(&app, get_req("/api/auth/session", Some(&unknown))).await;
    assert_eq!(gone.status, 401);
    // A late 401 from one tab must not wipe a session another tab has just
    // logged in with: the browser applies Set-Cookie to the jar, whichever
    // token the request carried.
    assert!(!gone.touches(COOKIE));
    assert!(gone.clears("__Host-hrmonitor_refresh"));
}

#[tokio::test]
async fn session_probe_drops_a_leftover_refresh_cookie() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let app = app(r.clone());
    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();
    let req = Request::builder()
        .uri("/api/auth/session")
        .header(
            header::COOKIE,
            format!("{COOKIE}={}; __Host-hrmonitor_refresh=sid.secret", s.token),
        )
        .body(Body::empty())
        .unwrap();
    let resp = send(&app, req).await;
    assert_eq!(resp.status, 200);
    assert!(resp.clears("__Host-hrmonitor_refresh"));
    assert!(!resp.touches(COOKIE));
}

#[tokio::test]
async fn logout_ends_this_session_only_and_is_idempotent() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let app = app(r.clone());
    let u = user();
    let now = unix_now_secs();
    let this = session::create(&mut r, &u, now).await.unwrap();
    let other_device = session::create(&mut r, &u, now).await.unwrap();

    let out = send(&app, post_req("/api/auth/logout", Some(&this.token))).await;
    assert_eq!(out.status, 204);
    assert!(out.clears(COOKIE));
    assert!(out.clears("__Host-hrmonitor_refresh"));
    // Cached finalized history must not outlive the login on this browser.
    assert_eq!(out.clear_site_data.as_deref(), Some("\"cache\""));

    // The same token is refused from now on...
    assert_eq!(
        send(&app, get_req("/api/whoami", Some(&this.token)))
            .await
            .status,
        401
    );
    // ...the other device is still signed in...
    assert_eq!(
        send(&app, get_req("/api/whoami", Some(&other_device.token)))
            .await
            .status,
        200
    );
    // ...and logging out again, or without any session, still succeeds.
    assert_eq!(
        send(&app, post_req("/api/auth/logout", Some(&this.token)))
            .await
            .status,
        204
    );
    assert_eq!(
        send(&app, post_req("/api/auth/logout", None)).await.status,
        204
    );
    assert_eq!(
        send(&app, post_req("/api/auth/logout", Some("garbage")))
            .await
            .status,
        204
    );
}

#[tokio::test]
async fn logout_all_ends_every_session_of_the_caller_only() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let app = app(r.clone());
    let (u, other) = (user(), user());
    let now = unix_now_secs();
    let here = session::create(&mut r, &u, now).await.unwrap();
    let elsewhere = session::create(&mut r, &u, now).await.unwrap();
    let theirs = session::create(&mut r, &other, now).await.unwrap();

    // Needs a live session.
    assert_eq!(
        send(&app, post_req("/api/auth/logout-all", None))
            .await
            .status,
        401
    );

    let out = send(&app, post_req("/api/auth/logout-all", Some(&here.token))).await;
    assert_eq!(out.status, 204);
    assert!(out.clears(COOKIE));
    assert_eq!(out.clear_site_data.as_deref(), Some("\"cache\""));

    for t in [&here.token, &elsewhere.token] {
        assert_eq!(
            send(&app, get_req("/api/whoami", Some(t))).await.status,
            401
        );
    }
    assert_eq!(
        send(&app, get_req("/api/whoami", Some(&theirs.token)))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn logout_endpoints_keep_the_origin_check() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let app = app(r.clone());
    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();

    for path in ["/api/auth/logout", "/api/auth/logout-all"] {
        for origin in [None, Some("https://evil.example")] {
            let mut b = Request::builder()
                .method("POST")
                .uri(path)
                .header(header::COOKIE, format!("{COOKIE}={}", s.token));
            if let Some(o) = origin {
                b = b.header(header::ORIGIN, o);
            }
            let resp = send(&app, b.body(Body::empty()).unwrap()).await;
            assert_eq!(resp.status, 403, "{path} {origin:?}");
        }
    }
    // A cross-site request must not have ended the session.
    assert_eq!(
        send(&app, get_req("/api/whoami", Some(&s.token)))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn an_unreachable_store_is_503_never_401_and_keeps_cookies() {
    let Some(url) = redis_url() else { return };
    let mut r = manager(&url).await;
    let mut proxy = Proxy::start(&url).await;
    let app = app(common::redis_conn::connect_lazy(&proxy.url(&url)).unwrap());
    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();
    assert_eq!(
        send(&app, get_req("/api/whoami", Some(&s.token)))
            .await
            .status,
        200
    );

    proxy.cut();

    let protected = send(&app, get_req("/api/whoami", Some(&s.token))).await;
    assert_eq!(protected.status, 503);
    assert!(protected.set_cookies.is_empty());

    let probe = send(&app, get_req("/api/auth/session", Some(&s.token))).await;
    assert_eq!(probe.status, 503);
    assert!(!probe.touches(COOKIE), "{:?}", probe.set_cookies);

    // A logout that could not revoke anything must not look like one.
    let out = send(&app, post_req("/api/auth/logout", Some(&s.token))).await;
    assert_eq!(out.status, 503);
    assert_eq!(
        out.clear_site_data, None,
        "a failed logout must not wipe the cache"
    );
    assert!(!out.touches(COOKIE), "{:?}", out.set_cookies);
    let out_all = send(&app, post_req("/api/auth/logout-all", Some(&s.token))).await;
    assert_eq!(out_all.status, 503);
    assert!(!out_all.touches(COOKIE));

    // The session itself was never touched...
    assert!(
        session::lookup(&mut r, &s.session.id, unix_now_secs())
            .await
            .unwrap()
            .is_some()
    );

    // ...so once Redis is back, the same cookie works again without a login.
    proxy.restore().await;
    let mut status = StatusCode::SERVICE_UNAVAILABLE;
    for _ in 0..50 {
        status = send(&app, get_req("/api/whoami", Some(&s.token)))
            .await
            .status;
        if status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, StatusCode::OK);

    // And a logout now really logs out.
    assert_eq!(
        send(&app, post_req("/api/auth/logout", Some(&s.token)))
            .await
            .status,
        204
    );
    assert_eq!(
        send(&app, get_req("/api/whoami", Some(&s.token)))
            .await
            .status,
        401
    );
}
