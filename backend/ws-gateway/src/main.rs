mod hub;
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
use tokio_util::sync::CancellationToken;

use common::auth::{AuthConfig, AuthContext};
use common::jwt::JwtVerifier;
use common::messages::{HeartRateReceived, PermissionChangeEvent, subjects};
use common::nats_backoff::{INITIAL_BACKOFF, advance_backoff};
use common::origin::OriginContext;
use common::redis_keys::{latest_bpm_key, latest_bpm_ttl_secs, serialize_latest_bpm};
use common::signal::{shutdown_signal, spawn_critical_task};
use common::time::unix_now_secs;

use crate::hub::{ConnectionLimiter, HrHub};
use crate::telemetry::Guard;

/// Default for `WS_MAX_CONNECTIONS_PER_USER`. A handful of tabs each showing
/// a couple of views fits comfortably; a runaway client does not.
const DEFAULT_MAX_CONNECTIONS_PER_USER: usize = 10;

/// `perm.changed` is a few events per user action, so one shared channel is
/// plenty; a socket that still lags just re-checks everything.
const PERM_BROADCAST_CAPACITY: usize = 1024;

pub struct WsState {
    pub db: sqlx::PgPool,
    pub redis: redis::aio::ConnectionManager,
    /// Per-user fan-out of `hr.received`.
    pub hr_hub: Arc<HrHub>,
    /// Fan-out of `perm.changed` to every socket that watches someone else.
    pub perm_broadcast: tokio_broadcast::Sender<PermissionChangeEvent>,
    /// Per-user cap on concurrently open sockets.
    pub conn_limiter: Arc<ConnectionLimiter>,
    pub auth_config: AuthConfig,
    /// Verify-only. ws-gateway enables `common`'s `jwt` feature but not
    /// `jwt-issue`, so no signing key or code that reads one exists in this
    /// binary at all.
    pub jwt_verifier: JwtVerifier,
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
    fn jwt_verifier(&self) -> &JwtVerifier {
        &self.jwt_verifier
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
         EXTRACT(EPOCH FROM received_at)::BIGINT AS received_at \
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

/// Subscribes to `subject` and hands every message that parses as `T` to
/// `on_msg`, resubscribing with exponential backoff whenever the subscription
/// fails or ends. Returns only on shutdown.
async fn run_nats_subscriber<T, F>(
    nats: async_nats::Client,
    subject: &'static str,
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
            r = nats.subscribe(subject) => r,
        };
        let mut sub = match sub_result {
            Ok(s) => {
                tracing::info!("Subscribed to {subject}");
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

#[tokio::main]
async fn main() {
    common::telemetry::init_tracing("ws_gateway=info");
    let metrics_handle = common::telemetry::install_metrics_recorder();

    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://hrmonitor:hrmonitor@localhost:5432/hrmonitor".into());

    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());

    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .connect(&database_url)
        .await
        .expect("Failed to initialize database");

    // Lazy: does not dial out, so Redis being down cannot stop this service from
    // starting, and the manager reconnects on its own afterwards. The only
    // failure left is a malformed URL.
    let redis_conn = common::redis_conn::connect_lazy(&redis_url).expect("Invalid REDIS_URL");

    let shutdown = CancellationToken::new();

    // Internal-only `/metrics` + `/healthz` on :9090. The public `/healthz` on
    // :3002 stays as it is for the existing Compose healthcheck.
    let admin =
        common::telemetry::serve_admin(metrics_handle, shutdown.clone().cancelled_owned()).await;
    let admin_task = tokio::spawn(admin);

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

    let hr_hub = Arc::new(HrHub::default());
    let (perm_tx, _) = tokio_broadcast::channel::<PermissionChangeEvent>(PERM_BROADCAST_CAPACITY);
    let max_connections_per_user = load_max_connections_per_user();

    let allowed_ws_origin = common::origin::load_allowed_origin();
    let public_origin = url::Url::parse(&allowed_ws_origin).expect("canonical origin must parse");
    let auth_config = AuthConfig::from_env(&public_origin);
    let jwt_verifier = JwtVerifier::from_env();
    tracing::info!(
        allowed_ws_origin = %allowed_ws_origin,
        access_cookie = %auth_config.access_cookie_name,
        max_connections_per_user,
        "Auth config and WS origin allowlist loaded"
    );

    // Detached task: flips the shutdown token when SIGTERM/SIGINT arrives.
    // Dropped with the tokio runtime at end of main.
    let _signal_task = tokio::spawn({
        let token = shutdown.clone();
        async move {
            shutdown_signal().await;
            tracing::info!("Received shutdown signal");
            token.cancel();
        }
    });

    let state = Arc::new(WsState {
        db: pool.clone(),
        redis: redis_conn.clone(),
        hr_hub: hr_hub.clone(),
        perm_broadcast: perm_tx.clone(),
        conn_limiter: Arc::new(ConnectionLimiter::new(max_connections_per_user)),
        auth_config,
        jwt_verifier,
        allowed_ws_origin,
        shutdown: shutdown.clone(),
    });

    // NATS subscribers. Every .await inside them is raced against
    // `shutdown.cancelled()` so they return cooperatively during HTTP
    // graceful shutdown.
    let _hr_sub_task = spawn_critical_task(
        "NATS hr.received subscriber",
        Some(shutdown.clone()),
        run_nats_subscriber(
            nats.clone(),
            subjects::HR_RECEIVED,
            shutdown.clone(),
            move |update: HeartRateReceived| hr_hub.publish(update),
        ),
    );

    // A dead permission feed would silently fall back to the 30 s re-check,
    // reopening the window this feed exists to close — so it is critical too.
    let _perm_sub_task = spawn_critical_task(
        "NATS perm.changed subscriber",
        Some(shutdown.clone()),
        run_nats_subscriber(
            nats.clone(),
            subjects::PERM_CHANGED,
            shutdown.clone(),
            move |event: PermissionChangeEvent| {
                // Err only means no socket is listening right now.
                let _ = perm_tx.send(event);
            },
        ),
    );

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

    let app = Router::new()
        .merge(public_routes)
        .merge(ws_routes)
        .with_state(state);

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

    // `shutdown` is already cancelled here, so the admin listener is draining.
    let _ = admin_task.await;

    tracing::info!("ws-gateway shut down gracefully");
}

#[cfg(test)]
mod tests {}
