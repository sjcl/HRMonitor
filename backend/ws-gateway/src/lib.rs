//! WebSocket fan-out (`hrmonitor ws`, or part of `hrmonitor all`).
//!
//! A library only: the `hrmonitor` binary owns process-wide setup (logging,
//! the metrics recorder, the `:9090` admin listener, signal handling) and
//! calls [`run`].

mod hr_subscriptions;
mod hub;
mod session_events;
#[cfg(test)]
mod session_tests;
mod telemetry;
mod ws;

use axum::Router;
use axum::middleware;
use axum::routing::get;
use futures_util::{StreamExt, TryStreamExt};
use redis::{ExistenceCheck, SetExpiry, SetOptions};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast as tokio_broadcast;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use common::auth::{AuthConfig, AuthContext};
use common::messages::{HeartRateReceived, PermissionChangeEvent, subjects};
use common::nats_backoff::{INITIAL_BACKOFF, advance_backoff};
use common::origin::OriginContext;
use common::redis_keys::{latest_bpm_key, latest_bpm_ttl_secs, serialize_latest_bpm};
use common::signal::spawn_critical_task;
use common::time::unix_now_secs;

use crate::hr_subscriptions::HrSubscriptionManager;
use crate::hub::{ConnectionLimiter, HrHub};
use crate::session_events::SessionSignal;
use crate::telemetry::Guard;

/// Default for `WS_MAX_CONNECTIONS_PER_USER`. A handful of tabs each showing
/// a couple of views fits comfortably; a runaway client does not.
const DEFAULT_MAX_CONNECTIONS_PER_USER: usize = 10;

/// `perm.changed` is a few events per user action, so one shared channel is
/// plenty; a socket that still lags just re-checks everything.
const PERM_BROADCAST_CAPACITY: usize = 1024;

/// Session revocations are one event per logout; same reasoning as above.
const SESSION_BROADCAST_CAPACITY: usize = 1024;

/// How often an open socket re-validates its session in Redis. The safety net
/// under the Pub/Sub revocation event that normally makes it immediate.
pub const RECHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Default for `WS_REAUTH_INTERVAL_SECS`: how often a socket that watches
/// someone else (or a group) re-runs its permission query in Postgres.
///
/// Only the safety net under `perm.changed`, which re-checks immediately, and
/// under its `Lagged` handling, which re-checks everything when events were
/// dropped. Left for this tick: a `perm.changed` lost in NATS (Core NATS is
/// at-most-once) and a user joining a group's view through a visibility
/// change, which `affects_group_view` defers to it. Both are bounded by this
/// interval; 300 s instead of 30 s is a tenth of the steady-state queries.
/// Separate from [`RECHECK_INTERVAL`]: a session check is one Redis read, and
/// session revocation keeps its 30 s bound.
pub const DEFAULT_REAUTH_INTERVAL: Duration = Duration::from_secs(300);

pub struct WsState {
    pub db: sqlx::PgPool,
    /// Session lookups and the latest-BPM cache.
    pub redis: redis::aio::ConnectionManager,
    /// Per-user fan-out of `hr.received.<user_id>`. Also decides which of
    /// those subjects are subscribed (see `hr_subscriptions`).
    pub hr_hub: Arc<HrHub>,
    /// Fan-out of `perm.changed` to every socket that watches someone else.
    pub perm_broadcast: tokio_broadcast::Sender<PermissionChangeEvent>,
    /// Fan-out of session revocations (Redis Pub/Sub) to every socket.
    session_events: tokio_broadcast::Sender<SessionSignal>,
    /// Per-user cap on concurrently open sockets.
    pub conn_limiter: Arc<ConnectionLimiter>,
    /// Validation only. ws-gateway enables `common`'s `web` feature but not
    /// `session-issue`, so this crate cannot create or revoke a session; a
    /// `hrmonitor` built with only the `ws` feature contains no such code.
    pub auth_config: AuthConfig,
    /// See [`RECHECK_INTERVAL`]. A field so tests can shorten it.
    recheck_interval: Duration,
    /// See [`DEFAULT_REAUTH_INTERVAL`]; `WS_REAUTH_INTERVAL_SECS` overrides it.
    reauth_interval: Duration,
    /// Canonical browser origin (`scheme://host[:port]`) allowed to open
    /// WebSocket connections. Derived from `PUBLIC_ORIGIN` at startup.
    pub allowed_ws_origin: String,
    pub shutdown: CancellationToken,
}

impl AuthContext for WsState {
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

impl OriginContext for WsState {
    fn allowed_origin(&self) -> &str {
        &self.allowed_ws_origin
    }
}

/// One-RTT upper bound for a warm-up Redis pipeline. Large enough to amortise
/// the round-trip, small enough that one reply stays well under socket buffers.
const WARM_UP_CHUNK_SIZE: usize = 500;

type WarmUpRow = (String, i32, i64, i64);

/// Sends a single pipelined `SET NX EX` batch for `chunk` and updates the
/// counters. No-op on empty. Rows whose `recorded_at` is already past
/// `LATEST_BPM_TTL_SECS` are dropped without ever entering the pipeline —
/// otherwise we'd resurrect stale readings that the snapshot path is supposed
/// to consider expired. Failures are warned and the chunk is dropped — warm-up
/// is best-effort.
async fn flush_chunk(
    chunk: &mut Vec<WarmUpRow>,
    redis_conn: &mut redis::aio::ConnectionManager,
    now: i64,
    warmed: &mut u64,
    nx_skipped: &mut u64,
    stale_skipped: &mut u64,
) {
    if chunk.is_empty() {
        return;
    }
    let mut pipe = redis::pipe();
    let mut pipeline_len: usize = 0;
    for (user_id, bpm, recorded_at, received_at) in chunk.iter() {
        let ttl = match latest_bpm_ttl_secs(now, *recorded_at) {
            Some(t) => t,
            None => {
                *stale_skipped += 1;
                continue;
            }
        };
        let update = HeartRateReceived {
            user_id: user_id.clone(),
            bpm: *bpm,
            recorded_at: *recorded_at,
            received_at: *received_at,
        };
        let value = serialize_latest_bpm(&update);
        let key = latest_bpm_key(user_id);
        let opts = SetOptions::default()
            .conditional_set(ExistenceCheck::NX)
            .with_expiration(SetExpiry::EX(ttl));
        pipe.set_options(&key, &value, opts);
        pipeline_len += 1;
    }
    let chunk_len = chunk.len();
    let first_user_id = chunk.first().map(|r| r.0.clone());
    let last_user_id = if chunk_len > 1 {
        chunk.last().map(|r| r.0.clone())
    } else {
        None
    };
    chunk.clear();

    // Every row in the chunk was stale — don't fire an empty pipeline; the
    // backend's behavior on a zero-command pipe is unspecified.
    if pipeline_len == 0 {
        return;
    }

    match pipe.query_async::<Vec<Option<String>>>(redis_conn).await {
        Ok(results) => {
            if results.len() != pipeline_len {
                tracing::warn!(
                    pipeline_len,
                    result_len = results.len(),
                    "warm-up pipeline result length mismatch"
                );
            }
            for r in results {
                if r.is_some() {
                    *warmed += 1;
                } else {
                    *nx_skipped += 1;
                }
            }
        }
        Err(e) => {
            tracing::warn!(
                chunk_len,
                pipeline_len,
                first_user_id = ?first_user_id,
                last_user_id = ?last_user_id,
                error = %e,
                "warm-up SET NX pipeline failed"
            );
        }
    }
}

/// Populates `latest_bpm:{user_id}` from the last 6h of `heart_rate_records`
/// using `SET NX EX`, so pulsoid-ingest's authoritative plain `SET` is never
/// overwritten. Failures are logged but not fatal — the WS self_heal path
/// will recover once writes resume.
///
/// Rows stream from Postgres and are flushed to Redis in `WARM_UP_CHUNK_SIZE`
/// pipelined batches. On shutdown we stop pulling new rows but flush the
/// buffered tail once so already-fetched work isn't discarded.
async fn warm_latest_bpm_cache(
    pool: sqlx::PgPool,
    mut redis_conn: redis::aio::ConnectionManager,
    shutdown: CancellationToken,
) {
    // SQL prefilter: drop rows already past the 6h horizon at query time so the
    // happy path doesn't pull six months of history. The final stale check
    // lives in `latest_bpm_ttl_secs` (called inside `flush_chunk`) — that
    // guarantees rows that crossed the horizon between the query and the flush
    // are still rejected, and centralises the boundary semantics.
    let mut stream = sqlx::query_as::<_, WarmUpRow>(
        "SELECT DISTINCT ON (user_id) user_id, bpm, \
         EXTRACT(EPOCH FROM recorded_at)::BIGINT AS recorded_at, \
         FLOOR(EXTRACT(EPOCH FROM received_at))::BIGINT AS received_at \
         FROM heart_rate_records \
         WHERE recorded_at >= NOW() - INTERVAL '6 hours' \
         ORDER BY user_id, recorded_at DESC, received_at DESC, id DESC",
    )
    .fetch(&pool);

    let now = unix_now_secs();
    let mut chunk: Vec<WarmUpRow> = Vec::with_capacity(WARM_UP_CHUNK_SIZE);
    let mut warmed = 0u64;
    let mut nx_skipped = 0u64;
    let mut stale_skipped = 0u64;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            row = stream.try_next() => match row {
                Ok(Some(r)) => {
                    chunk.push(r);
                    if chunk.len() >= WARM_UP_CHUNK_SIZE {
                        flush_chunk(
                            &mut chunk,
                            &mut redis_conn,
                            now,
                            &mut warmed,
                            &mut nx_skipped,
                            &mut stale_skipped,
                        )
                        .await;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::error!(error = %e, "warm-up DB scan failed mid-stream");
                    break;
                }
            }
        }
    }

    // Flush the buffered tail: cancel (and mid-stream DB errors) stop new
    // reads, but rows we already paid to fetch are still best-effort-warmable.
    flush_chunk(
        &mut chunk,
        &mut redis_conn,
        now,
        &mut warmed,
        &mut nx_skipped,
        &mut stale_skipped,
    )
    .await;
    tracing::info!(
        warmed,
        nx_skipped,
        stale_skipped,
        cancelled = shutdown.is_cancelled(),
        "Warmed latest_bpm cache from DB"
    );
}

/// Reads `WS_MAX_CONNECTIONS_PER_USER`. A value that is set but unusable is a
/// deployment mistake, so it stops startup rather than silently becoming the
/// default.
fn load_max_connections_per_user() -> usize {
    match std::env::var("WS_MAX_CONNECTIONS_PER_USER") {
        Ok(raw) => match raw.trim().parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => panic!("WS_MAX_CONNECTIONS_PER_USER must be a positive integer, got {raw:?}"),
        },
        Err(_) => DEFAULT_MAX_CONNECTIONS_PER_USER,
    }
}

/// How long a subscription lives, which decides how loudly a successful
/// subscribe is logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubscriptionKind {
    /// Held for the whole process (`perm.changed`): subscribing is rare and
    /// worth an `info` line.
    Resident,
    /// Follows a watched user (`hr.received.<user_id>`): starts and stops as
    /// pages open and close, so success is only `debug`. Failures and
    /// unexpected ends still warn.
    PerUser,
}

/// Subscribes to `subject` and hands every message that parses as `T` to
/// `on_msg`, resubscribing with exponential backoff whenever the subscription
/// fails or ends. Returns only on shutdown.
async fn run_nats_subscriber<T, F>(
    nats: async_nats::Client,
    subject: String,
    kind: SubscriptionKind,
    shutdown: CancellationToken,
    mut on_msg: F,
) where
    T: serde::de::DeserializeOwned,
    F: FnMut(T),
{
    let mut backoff = INITIAL_BACKOFF;
    loop {
        let sub_result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            r = nats.subscribe(subject.clone()) => r,
        };
        let mut sub = match sub_result {
            Ok(s) => {
                match kind {
                    SubscriptionKind::Resident => tracing::info!("Subscribed to {subject}"),
                    SubscriptionKind::PerUser => tracing::debug!("Subscribed to {subject}"),
                }
                s
            }
            Err(e) => {
                tracing::warn!("Failed to subscribe to {subject}: {e}; retrying in {backoff:?}");
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = advance_backoff(backoff);
                continue;
            }
        };

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                next = sub.next() => match next {
                    Some(msg) => {
                        // Receiving any message proves the subscription is
                        // healthy; reset the resubscribe backoff.
                        backoff = INITIAL_BACKOFF;
                        match serde_json::from_slice::<T>(&msg.payload) {
                            Ok(value) => on_msg(value),
                            Err(e) => tracing::warn!("Failed to parse {subject} event: {e}"),
                        }
                    }
                    None => break,
                }
            }
        }

        // A "subscribe succeeds → stream ends immediately" flap must not
        // hot-loop: back off exponentially here, reset only on a received
        // message above.
        backoff = advance_backoff(backoff);
        tracing::warn!("{subject} subscription ended; resubscribing in {backoff:?}");
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
    }
}

/// One user's `hr.received.<user_id>` feed into the hub, until `cancel`.
async fn run_user_hr_subscriber(
    nats: async_nats::Client,
    hr_hub: Arc<HrHub>,
    user_id: String,
    cancel: CancellationToken,
) {
    let subject = match subjects::hr_received_for(&user_id) {
        Ok(s) => s,
        Err(e) => {
            // Unreachable for real ids (UUIDs). Such a user gets no live
            // updates; the snapshot / self-heal path still serves them.
            tracing::warn!(user_id = %user_id, "Not subscribing to hr.received: user_id {e}");
            return;
        }
    };
    run_nats_subscriber(
        nats,
        subject,
        SubscriptionKind::PerUser,
        cancel,
        move |update: HeartRateReceived| {
            // The subject already names the user; a mismatching payload is a
            // publisher bug and must not reach another user's viewers.
            if update.user_id == user_id {
                hr_hub.publish(update);
            } else {
                tracing::warn!(
                    subject_user_id = %user_id,
                    payload_user_id = %update.user_id,
                    "Dropped hr.received whose payload names another user"
                );
            }
        },
    )
    .await;
}

/// Default size of ws-gateway's own pool. Override with
/// `WS_DB_MAX_CONNECTIONS`.
pub const DEFAULT_DB_MAX_CONNECTIONS: u32 = 10;

/// The WebSocket routes and their guards.
fn router(state: Arc<WsState>) -> Router {
    let ws_routes = Router::new()
        .route("/api/ws/me", get(ws::my_heart_rate_ws))
        .route("/api/ws/users/{id}", get(ws::user_heart_rate_ws))
        .route("/api/ws/groups/{id}", get(ws::group_heart_rate_ws))
        // Each guard is bracketed by a stamp (inside) and a counter (outside)
        // so `ws_connections_rejected_total` can tell an Origin 403 from a
        // view-permission 403. See `telemetry`. The last `.layer()` is the
        // outermost, so read this bottom-up: origin → auth → handler.
        .layer(middleware::from_fn(telemetry::count_handler_refusals))
        .layer(middleware::from_fn_with_state(
            Guard::Auth,
            telemetry::stamp,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            common::auth::require_auth::<WsState>,
        ))
        .layer(middleware::from_fn_with_state(
            Guard::Auth,
            telemetry::count_unstamped,
        ))
        .layer(middleware::from_fn_with_state(
            Guard::Origin,
            telemetry::stamp,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            common::origin::require_origin_always::<WsState>,
        ))
        .layer(middleware::from_fn_with_state(
            Guard::Origin,
            telemetry::count_unstamped,
        ));

    // Deliberately static: liveness, not readiness. Redis goes through
    // `ConnectionManager`, which reconnects by itself after a restart or a blip
    // (see `common::redis_conn`). Checking Redis here would mark the container
    // unhealthy during precisely the window it is already recovering in, which is
    // worse than reporting nothing.
    let public_routes = Router::new().route("/healthz", get(|| async { "ok" }));

    Router::new()
        .merge(public_routes)
        .merge(ws_routes)
        .with_state(state)
}

/// Serve WebSockets on `:3002` until `shutdown` is cancelled.
///
/// Validates sessions; never creates or revokes one.
pub async fn run(shutdown: CancellationToken) {
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://hrmonitor:hrmonitor@localhost:5432/hrmonitor".into());

    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());

    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(common::env::positive_u32_or(
            "WS_DB_MAX_CONNECTIONS",
            DEFAULT_DB_MAX_CONNECTIONS,
        ))
        .connect(&database_url)
        .await
        .expect("Failed to initialize database");

    // Lazy: does not dial out, so Redis being down cannot stop this service from
    // starting, and the manager reconnects on its own afterwards. The only
    // failure left is a malformed URL.
    let redis_conn = common::redis_conn::connect_lazy(&redis_url).expect("Invalid REDIS_URL");

    // Warm latest_bpm cache in the background so axum::serve can start
    // accepting WS upgrades immediately. `SET NX EX` preserves any fresher
    // value pulsoid-ingest has already written, so warm-up ordering against
    // live writes is a non-issue. Clients that connect mid-warm-up may see
    // a null initial snapshot for inactive users; the WS handler's 10s
    // self_heal_interval converts that to an Update once warm-up lands.
    //
    // The task builds its own connection so its 500-command pipelines cannot
    // queue in front of WS read_snapshot() MGETs on the connection stored in
    // WsState.
    //
    // This must stay a separate `connect_lazy` call and must NOT become
    // `state.redis.clone()`: clones of a ConnectionManager share one multiplexed
    // connection, so cloning would put the warm-up pipelines back onto the same
    // socket as read_snapshot() and silently undo this isolation. A second call
    // is what gives us a second socket.
    let _warm_up_task = tokio::spawn({
        let pool = pool.clone();
        let redis_url = redis_url.clone();
        let shutdown = shutdown.clone();
        async move {
            // Cannot fail on Redis being down (lazy), only on a malformed URL —
            // which the primary connection above would already have panicked on.
            // Kept as a warn-and-return anyway: warm-up is best-effort and must
            // never take the service down.
            let conn = match common::redis_conn::connect_lazy(&redis_url) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "warm-up Redis connection unavailable; skipping warm-up \
                         — self_heal will recover"
                    );
                    return;
                }
            };
            warm_latest_bpm_cache(pool, conn, shutdown).await;
        }
    });

    let nats = async_nats::connect(&nats_url)
        .await
        .expect("Failed to connect to NATS");

    tracing::info!("Connected to NATS at {nats_url}");

    let (watch_tx, watch_rx) = mpsc::unbounded_channel::<String>();
    let hr_hub = Arc::new(HrHub::with_watch_notifier(watch_tx));
    let (perm_tx, _) = tokio_broadcast::channel::<PermissionChangeEvent>(PERM_BROADCAST_CAPACITY);
    let max_connections_per_user = load_max_connections_per_user();

    let allowed_ws_origin = common::origin::load_allowed_origin();
    let public_origin = url::Url::parse(&allowed_ws_origin).expect("canonical origin must parse");
    let auth_config = AuthConfig::from_env(&public_origin);
    let (session_tx, _) = tokio_broadcast::channel::<SessionSignal>(SESSION_BROADCAST_CAPACITY);
    let reauth_interval = Duration::from_secs(u64::from(common::env::positive_u32_or(
        "WS_REAUTH_INTERVAL_SECS",
        DEFAULT_REAUTH_INTERVAL.as_secs() as u32,
    )));
    tracing::info!(
        allowed_ws_origin = %allowed_ws_origin,
        session_cookie = %auth_config.session_cookie_name,
        max_connections_per_user,
        reauth_interval_secs = reauth_interval.as_secs(),
        "Auth config and WS origin allowlist loaded"
    );

    let state = Arc::new(WsState {
        db: pool.clone(),
        redis: redis_conn.clone(),
        hr_hub: hr_hub.clone(),
        perm_broadcast: perm_tx.clone(),
        session_events: session_tx.clone(),
        conn_limiter: Arc::new(ConnectionLimiter::new(max_connections_per_user)),
        auth_config,
        recheck_interval: RECHECK_INTERVAL,
        reauth_interval,
        allowed_ws_origin,
        shutdown: shutdown.clone(),
    });

    // NATS subscribers. Every .await inside them is raced against
    // `shutdown.cancelled()` so they return cooperatively during HTTP
    // graceful shutdown.
    //
    // Heart rates: one `hr.received.<user_id>` subscription per watched user,
    // started and stopped by a single manager task that follows the hub. A
    // dead manager would stop live updates for every newly watched user, so
    // it is critical like the old catch-all subscription it replaces.
    let _hr_sub_task = spawn_critical_task(
        "NATS hr.received subscription manager",
        Some(shutdown.clone()),
        HrSubscriptionManager::new(hr_hub.clone(), {
            let nats = nats.clone();
            let hr_hub = hr_hub.clone();
            move |user_id: String, cancel: CancellationToken| {
                tokio::spawn(run_user_hr_subscriber(
                    nats.clone(),
                    hr_hub.clone(),
                    user_id,
                    cancel,
                ))
            }
        })
        .run(watch_rx, shutdown.clone()),
    );

    // A dead permission feed would silently fall back to the 30 s re-check,
    // reopening the window this feed exists to close — so it is critical too.
    let _perm_sub_task = spawn_critical_task(
        "NATS perm.changed subscriber",
        Some(shutdown.clone()),
        run_nats_subscriber(
            nats.clone(),
            subjects::PERM_CHANGED.to_owned(),
            SubscriptionKind::Resident,
            shutdown.clone(),
            move |event: PermissionChangeEvent| {
                // Err only means no socket is listening right now.
                let _ = perm_tx.send(event);
            },
        ),
    );

    // Session revocations. A dead listener would leave logouts to the 30 s
    // re-check alone, so it is critical like the NATS feeds above. Its own
    // Pub/Sub connection: a subscribed connection can carry nothing else.
    let _session_sub_task = spawn_critical_task(
        "Redis session revocation subscriber",
        Some(shutdown.clone()),
        session_events::run_revocation_listener(
            redis::Client::open(redis_url.as_str()).expect("Invalid REDIS_URL"),
            session_tx,
            shutdown.clone(),
        ),
    );

    let app = router(state);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3002")
        .await
        .expect("Failed to bind to port 3002");

    tracing::info!("Server listening on 0.0.0.0:3002");

    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .await;

    if let Err(e) = serve_result {
        tracing::error!("Server error: {e}");
        std::process::exit(1);
    }

    // Best-effort: ws-gateway publishes nothing on NATS, so a
    // timed-out flush drops only UNSUB/PING-class frames. We log and exit
    // 0 to keep total shutdown inside the Compose 10s grace. Revisit if
    // this service ever gains a publish responsibility.
    match tokio::time::timeout(Duration::from_secs(1), nats.flush()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("NATS flush on shutdown failed: {e}"),
        Err(_) => tracing::warn!("NATS flush timed out after 1s on shutdown"),
    }

    tracing::info!("ws-gateway shut down gracefully");
}

#[cfg(test)]
mod nats_tests {
    //! Runs only when `NATS_URL` points at a NATS server.

    use super::*;
    use futures_util::StreamExt;

    async fn nats() -> Option<async_nats::Client> {
        match std::env::var("NATS_URL") {
            Ok(u) if !u.trim().is_empty() => Some(
                async_nats::connect(u)
                    .await
                    .expect("NATS_URL is set but unreachable"),
            ),
            _ => {
                eprintln!("SKIP: NATS_URL is not set.");
                None
            }
        }
    }

    fn hr(user_id: &str, bpm: i32) -> HeartRateReceived {
        HeartRateReceived {
            user_id: user_id.into(),
            bpm,
            recorded_at: 1,
            received_at: 1,
        }
    }

    /// Publish `bpm` for `user` until `sub` yields it: covers the gap until the
    /// manager's SUB has reached the server.
    async fn publish_until_seen(
        nats: &async_nats::Client,
        sub: &mut crate::hub::UserSubscription,
        user: &str,
        bpm: i32,
    ) {
        let subject = subjects::hr_received_for(user).unwrap();
        let payload = serde_json::to_vec(&hr(user, bpm)).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                nats.publish(subject.clone(), payload.clone().into())
                    .await
                    .unwrap();
                nats.flush().await.unwrap();
                if let Ok(Some(Ok(u))) =
                    tokio::time::timeout(Duration::from_millis(50), sub.next()).await
                {
                    assert_eq!(u, hr(user, bpm));
                    return;
                }
            }
        })
        .await
        .expect("update never arrived");
    }

    #[tokio::test]
    async fn per_user_subjects_follow_the_hub() {
        let Some(nats) = nats().await else { return };
        let suffix = uuid_like();
        let (a, b) = (format!("a-{suffix}"), format!("b-{suffix}"));

        let (watch_tx, watch_rx) = mpsc::unbounded_channel();
        let hub = Arc::new(HrHub::with_watch_notifier(watch_tx));
        let shutdown = CancellationToken::new();
        let manager = tokio::spawn(
            HrSubscriptionManager::new(hub.clone(), {
                let nats = nats.clone();
                let hub = hub.clone();
                move |user_id: String, cancel: CancellationToken| {
                    tokio::spawn(run_user_hr_subscriber(
                        nats.clone(),
                        hub.clone(),
                        user_id,
                        cancel,
                    ))
                }
            })
            .run(watch_rx, shutdown.clone()),
        );

        let mut sa = hub.subscribe(&a);
        publish_until_seen(&nats, &mut sa, &a, 70).await;

        // Unwatch, re-watch at once: the new subscription must work.
        drop(sa);
        let mut sa = hub.subscribe(&a);
        publish_until_seen(&nats, &mut sa, &a, 71).await;

        // A payload naming b on a's subject must not reach b's viewers: if
        // it leaked, sb would see 99 before 81 and publish_until_seen fails.
        let mut sb = hub.subscribe(&b);
        publish_until_seen(&nats, &mut sb, &b, 80).await;
        nats.publish(
            subjects::hr_received_for(&a).unwrap(),
            serde_json::to_vec(&hr(&b, 99)).unwrap().into(),
        )
        .await
        .unwrap();
        publish_until_seen(&nats, &mut sa, &a, 72).await;
        publish_until_seen(&nats, &mut sb, &b, 81).await;

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), manager)
            .await
            .expect("manager must stop on shutdown")
            .unwrap();
    }

    fn uuid_like() -> String {
        format!(
            "{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }
}
