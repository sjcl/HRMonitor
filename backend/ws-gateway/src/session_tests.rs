//! Session revocation for open WebSockets, end to end against a real Redis.
//!
//! Each test serves the real router on an ephemeral port, opens real
//! WebSockets with a session cookie, and ends sessions through the same
//! `common::session` functions api-backend's logout handlers call. Only
//! `/api/ws/me` is used: it needs no database, so a pool that never connects
//! is enough.
//!
//! Skipped (with a message) when `REDIS_URL` is unset; required in CI. Every
//! test uses fresh random user ids, so runs cannot collide.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::{self, Message as TMessage};
use tokio_util::sync::CancellationToken;

use common::auth::AuthConfig;
use common::redis_keys::session_key;
use common::session::{self, REVOCATION_CHANNEL, SESSION_TTL_SECS, SessionRevoked};
use common::time::unix_now_secs;

use crate::hub::{ConnectionLimiter, HrHub};
use crate::session_events::{SessionSignal, run_revocation_listener};
use crate::ws::{SessionWatch, session_ended_close_frame};
use crate::{RECHECK_INTERVAL, WsState, router};

const ORIGIN: &str = "https://hr.example.test";
const COOKIE: &str = "__Host-hrmonitor_session";

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

fn redis_url() -> Option<String> {
    match std::env::var("REDIS_URL") {
        Ok(u) if !u.trim().is_empty() => Some(u),
        _ => {
            assert!(
                std::env::var("CI").is_err(),
                "REDIS_URL must be set in CI: these are the only end-to-end tests of \
                 WebSocket session revocation"
            );
            eprintln!("SKIP: REDIS_URL is not set.");
            None
        }
    }
}

async fn manager(url: &str) -> redis::aio::ConnectionManager {
    let client = redis::Client::open(url).unwrap();
    redis::aio::ConnectionManager::new_with_config(client, common::redis_conn::manager_config())
        .await
        .expect("REDIS_URL is set but unreachable")
}

fn user() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("test-user-{nanos:x}-{n}")
}

/// A running gateway.
struct Gateway {
    addr: SocketAddr,
    state: Arc<WsState>,
    shutdown: CancellationToken,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Serve the gateway with its session store at `state_redis_url`, and wait
/// until its revocation listener is subscribed.
async fn start(state_redis_url: &str, recheck_interval: Duration) -> Gateway {
    let shutdown = CancellationToken::new();
    let (session_tx, mut session_rx) = broadcast::channel(64);
    let (perm_tx, _) = broadcast::channel(16);
    let (watch_tx, _watch_rx) = mpsc::unbounded_channel();
    let state = Arc::new(WsState {
        db: sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap(),
        redis: common::redis_conn::connect_lazy(state_redis_url).unwrap(),
        hr_hub: Arc::new(HrHub::with_watch_notifier(watch_tx)),
        perm_broadcast: perm_tx,
        session_events: session_tx.clone(),
        conn_limiter: Arc::new(ConnectionLimiter::new(100)),
        auth_config: AuthConfig::resolve(false, &url::Url::parse(ORIGIN).unwrap()).unwrap(),
        recheck_interval,
        reauth_interval: crate::DEFAULT_REAUTH_INTERVAL,
        allowed_ws_origin: ORIGIN.into(),
        shutdown: shutdown.clone(),
    });

    tokio::spawn(run_revocation_listener(
        redis::Client::open(state_redis_url).unwrap(),
        session_tx,
        shutdown.clone(),
    ));
    // The listener announces every (re)subscription with a Resync.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(session_rx.recv().await, Ok(SessionSignal::Resync)) {}
    })
    .await
    .expect("revocation listener never subscribed");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    let token = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(token.cancelled_owned())
            .await
            .unwrap();
    });
    Gateway {
        addr,
        state,
        shutdown,
    }
}

async fn open(gw: &Gateway, token: Option<&str>) -> Result<Ws, tungstenite::Error> {
    use tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{}/api/ws/me", gw.addr)
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("Origin", ORIGIN.parse().unwrap());
    if let Some(t) = token {
        req.headers_mut()
            .insert("Cookie", format!("{COOKIE}={t}").parse().unwrap());
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    // The initial snapshot proves the socket got past its own session check.
    match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
        Ok(Some(Ok(TMessage::Text(t)))) => assert!(t.contains("snapshot"), "{t}"),
        other => panic!("expected the initial snapshot, got {other:?}"),
    }
    Ok(ws)
}

fn upgrade_status(err: tungstenite::Error) -> u16 {
    match err {
        tungstenite::Error::Http(resp) => resp.status().as_u16(),
        other => panic!("expected an HTTP refusal, got {other:?}"),
    }
}

/// Wait for a Close frame and return its code.
async fn close_code(ws: &mut Ws, within: Duration) -> u16 {
    tokio::time::timeout(within, async {
        loop {
            match ws.next().await {
                Some(Ok(TMessage::Close(Some(f)))) => return u16::from(f.code),
                Some(Ok(TMessage::Close(None))) | None => panic!("closed without a code"),
                Some(Ok(_)) => continue,
                Some(Err(e)) => panic!("socket error before Close: {e}"),
            }
        }
    })
    .await
    .expect("socket was not closed in time")
}

/// The socket stays open (no Close, no error) for `for_`.
async fn stays_open(ws: &mut Ws, for_: Duration) {
    let _ = tokio::time::timeout(for_, async {
        loop {
            match ws.next().await {
                Some(Ok(TMessage::Close(f))) => panic!("unexpectedly closed: {f:?}"),
                None | Some(Err(_)) => panic!("unexpectedly ended"),
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
}

#[tokio::test]
async fn upgrade_requires_a_live_session() {
    let Some(url) = redis_url() else { return };
    let gw = start(&url, RECHECK_INTERVAL).await;
    let mut r = manager(&url).await;

    assert_eq!(upgrade_status(open(&gw, None).await.unwrap_err()), 401);
    assert_eq!(
        upgrade_status(open(&gw, Some("not-a-token")).await.unwrap_err()),
        401
    );
    let (unknown, _) = session::generate_token();
    assert_eq!(
        upgrade_status(open(&gw, Some(&unknown)).await.unwrap_err()),
        401
    );

    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();
    let ws = open(&gw, Some(&s.token))
        .await
        .expect("a live session connects");
    drop(ws);

    session::revoke(&mut r, &s.session.id, unix_now_secs())
        .await
        .unwrap();
    assert_eq!(
        upgrade_status(open(&gw, Some(&s.token)).await.unwrap_err()),
        401,
        "a revoked session must not open new sockets"
    );
}

#[tokio::test]
async fn logout_closes_that_sessions_sockets_only() {
    let Some(url) = redis_url() else { return };
    let gw = start(&url, RECHECK_INTERVAL).await;
    let mut r = manager(&url).await;
    let u = user();
    let now = unix_now_secs();
    let a = session::create(&mut r, &u, now).await.unwrap();
    let b = session::create(&mut r, &u, now).await.unwrap();

    let mut a1 = open(&gw, Some(&a.token)).await.unwrap();
    let mut a2 = open(&gw, Some(&a.token)).await.unwrap();
    let mut b1 = open(&gw, Some(&b.token)).await.unwrap();

    session::revoke(&mut r, &a.session.id, now).await.unwrap();

    // Well inside the 30 s re-check: this is the Pub/Sub path.
    assert_eq!(close_code(&mut a1, Duration::from_secs(5)).await, 4401);
    assert_eq!(close_code(&mut a2, Duration::from_secs(5)).await, 4401);
    stays_open(&mut b1, Duration::from_millis(500)).await;
}

#[tokio::test]
async fn logout_all_closes_every_socket_of_that_user_and_no_one_else() {
    let Some(url) = redis_url() else { return };
    let gw = start(&url, RECHECK_INTERVAL).await;
    let mut r = manager(&url).await;
    let (u, other) = (user(), user());
    let now = unix_now_secs();
    let a = session::create(&mut r, &u, now).await.unwrap();
    let b = session::create(&mut r, &u, now).await.unwrap();
    let o = session::create(&mut r, &other, now).await.unwrap();

    let mut wa = open(&gw, Some(&a.token)).await.unwrap();
    let mut wb = open(&gw, Some(&b.token)).await.unwrap();
    let mut wo = open(&gw, Some(&o.token)).await.unwrap();

    assert_eq!(session::revoke_all(&mut r, &u).await.unwrap(), 2);

    assert_eq!(close_code(&mut wa, Duration::from_secs(5)).await, 4401);
    assert_eq!(close_code(&mut wb, Duration::from_secs(5)).await, 4401);
    stays_open(&mut wo, Duration::from_millis(500)).await;
}

#[tokio::test]
async fn a_stale_revocation_event_does_not_close_a_newer_session() {
    let Some(url) = redis_url() else { return };
    let gw = start(&url, RECHECK_INTERVAL).await;
    let mut r = manager(&url).await;
    let u = user();
    let old = session::create(&mut r, &u, unix_now_secs()).await.unwrap();
    session::revoke_all(&mut r, &u).await.unwrap();

    // Logged in again after "log out everywhere"...
    let fresh = session::create(&mut r, &u, unix_now_secs()).await.unwrap();
    let mut ws = open(&gw, Some(&fresh.token)).await.unwrap();

    // ...and the old event arrives (again) late. It names the old id only.
    let replay = serde_json::to_string(&SessionRevoked {
        user_id: u.clone(),
        sessions: vec![old.session.id.as_str().to_string()],
    })
    .unwrap();
    let _: i64 = redis::cmd("PUBLISH")
        .arg(REVOCATION_CHANNEL)
        .arg(replay)
        .query_async(&mut r)
        .await
        .unwrap();

    stays_open(&mut ws, Duration::from_millis(800)).await;
}

#[tokio::test]
async fn reaching_the_absolute_expiry_closes_the_socket() {
    let Some(url) = redis_url() else { return };
    let gw = start(&url, RECHECK_INTERVAL).await;
    let mut r = manager(&url).await;
    // Created "almost 30 days ago": two seconds of life left.
    let s = session::create(&mut r, &user(), unix_now_secs() - SESSION_TTL_SECS + 2)
        .await
        .unwrap();
    let mut ws = open(&gw, Some(&s.token)).await.unwrap();
    assert_eq!(close_code(&mut ws, Duration::from_secs(5)).await, 4401);
}

#[tokio::test]
async fn a_missed_event_is_caught_by_the_periodic_recheck() {
    let Some(url) = redis_url() else { return };
    let gw = start(&url, Duration::from_secs(1)).await;
    let mut r = manager(&url).await;
    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();
    let mut ws = open(&gw, Some(&s.token)).await.unwrap();

    // Deleted without any PUBLISH: as if the event was lost.
    let _: i64 = redis::cmd("DEL")
        .arg(session_key(s.session.id.as_str()))
        .query_async(&mut r)
        .await
        .unwrap();

    assert_eq!(close_code(&mut ws, Duration::from_secs(5)).await, 4401);
}

#[tokio::test]
async fn a_revocation_between_the_upgrade_and_the_subscription_is_not_missed() {
    let Some(url) = redis_url() else { return };
    let gw = start(&url, RECHECK_INTERVAL).await;
    let mut r = manager(&url).await;
    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();
    // What the upgrade's middleware saw...
    let validated = session::lookup(&mut r, &s.session.id, unix_now_secs())
        .await
        .unwrap()
        .unwrap();
    // ...then the session ends before the socket subscribes to revocations.
    session::revoke(&mut r, &s.session.id, unix_now_secs())
        .await
        .unwrap();

    let mut watch = SessionWatch::new(&gw.state, validated);
    let (_, frame) = watch
        .verify(&gw.state)
        .await
        .expect("the socket's own first check must catch it");
    assert_eq!(frame, session_ended_close_frame());
}

// --- Redis outage ----------------------------------------------------------

/// A TCP proxy to Redis that can be cut, standing in for a Redis outage that
/// only this gateway sees.
struct Proxy {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Proxy {
    async fn start(redis_url: &str) -> Self {
        let mut url = url::Url::parse(redis_url).unwrap();
        let target = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap_or(6379));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        url.set_host(Some("127.0.0.1")).unwrap();
        url.set_port(Some(addr.port())).unwrap();
        let task = tokio::spawn(async move {
            // Dropping the set (when this task is aborted) aborts every
            // connection, so cutting the proxy cuts live connections too.
            let mut conns = tokio::task::JoinSet::new();
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    return;
                };
                let target = target.clone();
                conns.spawn(async move {
                    if let Ok(mut out) = TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
                    }
                });
            }
        });
        Self {
            url: url.to_string(),
            task,
        }
    }

    fn cut(&self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn an_unreachable_session_store_refuses_upgrades_and_ends_open_sockets_with_1013() {
    let Some(url) = redis_url() else { return };
    let proxy = Proxy::start(&url).await;
    let gw = start(&proxy.url, Duration::from_secs(1)).await;
    let mut r = manager(&url).await;
    let s = session::create(&mut r, &user(), unix_now_secs())
        .await
        .unwrap();
    let mut ws = open(&gw, Some(&s.token)).await.unwrap();

    proxy.cut();

    // Not treated as a logout (4401), and not streamed on forever either.
    assert_eq!(close_code(&mut ws, Duration::from_secs(10)).await, 1013);
    // The session itself is untouched...
    assert!(
        session::lookup(&mut r, &s.session.id, unix_now_secs())
            .await
            .unwrap()
            .is_some()
    );
    // ...but this gateway cannot vouch for it, so it lets nobody in.
    assert_eq!(
        upgrade_status(open(&gw, Some(&s.token)).await.unwrap_err()),
        503
    );
}
