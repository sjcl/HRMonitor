//! Pulsoid ingest (`hrmonitor ingest`, or part of `hrmonitor all`): one
//! WebSocket worker per connected user, the shared history publisher (rows →
//! NATS JetStream `hr.history.v1`, stored by `hrmonitor history-writer`), and
//! the proactive OAuth token refresher.
//!
//! A library only: the `hrmonitor` binary owns process-wide setup (logging,
//! the metrics recorder, the `:9090` admin listener, signal handling) and
//! calls [`run`].

pub mod history_publisher;
mod models;
mod refresher;
mod shard;
mod worker;
mod worker_manager;

use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use common::history::{HistoryNames, StreamSettings};
use common::messages::{ConnectionChangeCommand, subjects};
use common::nats_backoff::{INITIAL_BACKOFF, advance_backoff};
use common::pulsoid_oauth::PulsoidOAuthConfig;
use common::signal::spawn_critical_task;
use common::token_encryption::TokenEncryption;
use history_publisher::{HistoryPublisher, JetStreamSink, PublisherConfig, StreamGate};
use shard::ShardConfig;
use worker_manager::WorkerManager;

/// Default size of the worker share of the pool. Override
/// with `INGEST_DB_MAX_CONNECTIONS`; the refresher's share is added on top.
pub const DEFAULT_DB_MAX_CONNECTIONS: u32 = 5;

/// Run workers, the history publisher and the token refresher until
/// `shutdown` is cancelled, then drain them (in-flight refreshes, queued
/// history up to its publish ack, NATS).
pub async fn run(shutdown: CancellationToken) {
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://hrmonitor:hrmonitor@localhost:5432/hrmonitor".into());

    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());

    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());

    // Load secrets and config BEFORE opening external connections so a
    // missing or invalid value fails fast without touching the DB or NATS.
    let encryption = Arc::new(TokenEncryption::from_env());
    // Refresh-only config: does NOT read `PULSOID_REDIRECT_URI`. The refresh
    // endpoint does not accept a redirect_uri and this service never calls
    // `authorization_url` or `exchange_code`.
    let oauth = PulsoidOAuthConfig::from_env_for_refresh();
    let refresh_concurrency: usize = match std::env::var("REFRESH_CONCURRENCY") {
        Ok(v) => v
            .parse()
            .expect("REFRESH_CONCURRENCY must be a positive integer"),
        Err(_) => 10,
    };
    assert!(
        refresh_concurrency >= 1,
        "REFRESH_CONCURRENCY must be >= 1, got {refresh_concurrency}"
    );
    // JetStream limits (validated; a bad value panics before any connection).
    let stream_settings = StreamSettings::from_env();
    let publisher_config = PublisherConfig {
        capacity: common::env::positive_u32_or("HISTORY_QUEUE_CAPACITY", 4096) as usize,
        max_inflight: common::env::positive_u32_or("HISTORY_PUBLISH_MAX_INFLIGHT", 8) as usize,
        shutdown_timeout: Duration::from_secs(common::env::positive_u32_or(
            "HISTORY_PUBLISH_SHUTDOWN_TIMEOUT_SECS",
            15,
        ) as u64),
        ..PublisherConfig::default()
    };
    tracing::info!(
        queue_capacity = publisher_config.capacity,
        max_rows = publisher_config.max_rows,
        max_delay_ms = publisher_config.max_delay.as_millis() as u64,
        max_inflight = publisher_config.max_inflight,
        "History publisher settings"
    );
    // Which users this process owns (`INGEST_SHARD_COUNT` /
    // `INGEST_SHARD_INDEX`). Panics on an out-of-range value, before any
    // connection is opened.
    let shard = ShardConfig::from_env();
    tracing::info!(
        shard_index = shard.index(),
        shard_count = shard.count(),
        "pulsoid-ingest shard"
    );
    // Label-free on purpose (label values stay fixed strings): with one
    // ingest per process, the scrape target already says which shard it is.
    metrics::gauge!("pulsoid_ingest_shard_index").set(shard.index() as f64);
    metrics::gauge!("pulsoid_ingest_shard_count").set(shard.count() as f64);

    // One pool for the workers and the token refresher (history no longer
    // touches the database here; history-writer has its own pool).
    //
    // Workers: `INGEST_DB_MAX_CONNECTIONS` (default
    // `DEFAULT_DB_MAX_CONNECTIONS`), as before the refresher moved in.
    //
    // Refresher: each in-flight refresh holds Tx A (advisory lock) on one
    // connection + Tx B or Tx C on a separate connection = 2 connections per
    // refresh at peak. The +4 covers the scanner's `fetch_all` SELECT,
    // `write_error_state` (which acquires a fresh connection while Tx A is
    // still held), and headroom. Sizing the pool for the sum keeps a burst
    // of refreshes from starving the workers' state writes and vice versa.
    //
    // This is a per-process limit. When running more than one instance
    // (e.g. one per shard), operators must keep the sum of all pool sizes
    // within the DB's `max_connections`.
    let ingest_connections =
        common::env::positive_u32_or("INGEST_DB_MAX_CONNECTIONS", DEFAULT_DB_MAX_CONNECTIONS);
    let pool_size = ingest_connections + (2 * refresh_concurrency + 4) as u32;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(pool_size)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&database_url)
        .await
        .expect("Failed to connect to database");

    tracing::info!(pool_size, "Connected to database");

    // Connect to NATS (live path: hr.received, connection.changed).
    let nats = async_nats::ConnectOptions::new()
        .name("hrmonitor-ingest-live")
        .connect(&nats_url)
        .await
        .expect("Failed to connect to NATS");

    tracing::info!("Connected to NATS at {nats_url}");

    // History gets a connection of its own (own socket and outbound buffer),
    // so publishes waiting on JetStream never queue in front of live traffic,
    // and a JetStream outage at startup does not stop this role.
    let history_nats =
        common::history::connect_dedicated(&nats_url, "hrmonitor-ingest-history").await;
    let names = HistoryNames::production();
    let js = async_nats::jetstream::new(history_nats.clone());
    let gate = StreamGate::pending();
    let stream_setup = tokio::spawn(guard_history_stream(
        js.clone(),
        names.clone(),
        stream_settings,
        gate.clone(),
        STREAM_RECHECK,
    ));

    // Redis for latest_bpm cache writes. Lazy: does not dial out, so Redis being
    // down cannot stop this service from starting, and the manager reconnects on
    // its own afterwards. The only failure left is a malformed URL.
    let redis_conn = common::redis_conn::connect_lazy(&redis_url).expect("Invalid REDIS_URL");

    // One history publisher shared by every worker: rows of all users are
    // published together in mini-batches.
    let sink = JetStreamSink {
        js,
        subject: names.subject.clone(),
        ack_timeout: publisher_config.ack_timeout,
        gate,
    };
    let (history_publisher, history_sender) = HistoryPublisher::spawn(sink, publisher_config);

    // Create worker manager and start all active workers
    let worker_manager = WorkerManager::new(
        pool.clone(),
        nats.clone(),
        redis_conn,
        history_sender,
        encryption.clone(),
        shard,
    );
    worker_manager.start_all_active().await;

    // Proactive OAuth token refresh. Publishes `CONNECTION_CHANGED` over NATS
    // on success (see `refresher::refresh`), which the subscriber below picks
    // up like a change made by api-backend.
    let refresher_task = spawn_critical_task(
        "Token refresher",
        Some(shutdown.clone()),
        refresher::run(
            pool,
            nats.clone(),
            encryption,
            oauth,
            shutdown.clone(),
            refresh_concurrency,
            shard,
        ),
    );

    let wm_events = worker_manager.clone();
    let wm_reconcile = worker_manager.clone();

    // Spawn connection.changed subscriber (fire-and-forget hint → reconcile_user).
    //
    // Wrapped in an outer reconnect loop so the task does not silently die if
    // the Subscriber stream ends (`async_nats` auto-reconnects the client but
    // does NOT re-install existing Subscriber handles). Subscribe failures and
    // a created subscription that later ends both back off exponentially; the
    // delay resets to the initial value once a message is received. This stops
    // a "subscribe succeeds → stream ends immediately" flap from hot-looping
    // (each iteration also runs a full reconcile()).
    let nats_events = nats.clone();
    let events_task = spawn_critical_task("Connection events subscriber", None, async move {
        let mut backoff = INITIAL_BACKOFF;
        loop {
            let mut connection_sub = match nats_events.subscribe(subjects::CONNECTION_CHANGED).await
            {
                Ok(s) => {
                    tracing::info!("Subscribed to {}", subjects::CONNECTION_CHANGED);
                    s
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to subscribe to {}: {e}; retrying in {:?}",
                        subjects::CONNECTION_CHANGED,
                        backoff
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = advance_backoff(backoff);
                    continue;
                }
            };

            // Gap-close: a NATS outage may have dropped connection.changed
            // events while the subscriber was down. Run one full reconcile()
            // so worker state catches up immediately instead of waiting for
            // the 60s periodic pass. On cold start this is redundant with
            // `start_all_active()` but cheap (one SELECT, no-op branches in
            // apply_db_state_for_user), so we keep it unconditional to avoid
            // a first-time vs. reconnect branch.
            wm_events.reconcile().await;

            while let Some(msg) = connection_sub.next().await {
                // Receiving any message proves the subscription is healthy.
                backoff = INITIAL_BACKOFF;
                match serde_json::from_slice::<ConnectionChangeCommand>(&msg.payload) {
                    Ok(cmd) => {
                        tracing::info!(
                            user_id = %cmd.user_id,
                            "Received connection change hint"
                        );
                        wm_events.reconcile_user(&cmd.user_id).await;
                    }
                    Err(e) => {
                        tracing::warn!("Failed to parse connection change command: {e}");
                    }
                }
            }

            backoff = advance_backoff(backoff);
            tracing::warn!(
                "{} subscription ended; resubscribing in {:?}",
                subjects::CONNECTION_CHANGED,
                backoff
            );
            tokio::time::sleep(backoff).await;
        }
    });

    // Spawn periodic DB reconciliation (every 60 seconds)
    let reconcile_task = spawn_critical_task("Reconciliation task", None, async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            wm_reconcile.reconcile().await;
        }
    });

    shutdown.cancelled().await;

    // Stop everything that can spawn workers before stopping the workers.
    // When this runs inside `hrmonitor all` the process lives on while the
    // other roles drain, so a reconcile tick or a connection-change hint
    // (including one the draining refresher publishes) must not bring a
    // worker back after `shutdown_all`. Awaiting each aborted handle makes
    // sure it has actually stopped; an aborted task does not trip the
    // critical-task exit.
    for task in [events_task, reconcile_task] {
        task.abort();
        let _ = task.await;
    }
    stream_setup.abort();

    // The refresher stops feeding new candidates but drains in-flight
    // refreshes (each may wait up to ~30s on Pulsoid; see
    // `stop_grace_period` in docker-compose.yml). Run that drain alongside
    // the worker shutdown so the two waits overlap instead of adding up.
    let (refresher_res, ()) = tokio::join!(refresher_task, async {
        // Stop all workers (abort + join each), so nothing new is queued...
        worker_manager.shutdown_all().await;
        // ...then publish what is still queued and wait for its acks (bounded
        // by HISTORY_PUBLISH_SHUTDOWN_TIMEOUT_SECS; never waits on the DB).
        history_publisher.close().await;
    });
    if let Err(e) = refresher_res {
        tracing::error!("Token refresher task failed during shutdown: {e}");
    }

    // Flush outbound NATS messages (including any final refresh hints)
    nats.flush().await.ok();
    let _ = tokio::time::timeout(Duration::from_secs(2), history_nats.flush()).await;

    tracing::info!("pulsoid-ingest shut down gracefully");
}

/// How often the guard re-checks a stream it has already accepted, so a
/// stream changed (or fixed) by an operator at runtime is noticed.
pub const STREAM_RECHECK: Duration = Duration::from_secs(60);

/// Create the history stream if it is missing, and keep checking it.
///
/// Runs in the background for the life of the role: the live path never waits
/// for it. Until the first check, publishes are retried (`stream_pending`).
/// Never deletes or re-creates a stream. A configuration difference that
/// breaks durability (memory storage, `DiscardOld`, another retention or
/// subject, unsupported `max_age`) closes the gate: rows are kept and retried
/// until the queue overflows (counted as lost), rather than written to a
/// stream that would silently drop them. Once an operator fixes the stream the
/// next check re-opens the gate (every `recheck`, [`STREAM_RECHECK`] in
/// production). Limit-only differences are reported and the stream is used
/// as it is. Public for the integration tests.
pub async fn guard_history_stream(
    js: async_nats::jetstream::Context,
    names: HistoryNames,
    settings: StreamSettings,
    gate: StreamGate,
    recheck: Duration,
) {
    use common::history::{
        EnsureError, StreamStatus, ensure_stream, jittered, next_backoff, report_mismatches,
        stream_config,
    };
    let config = stream_config(&names, &settings);
    let mut backoff = Duration::from_secs(1);
    // Last differences reported, to log only on change.
    let mut last: Option<Vec<common::history::Mismatch>> = None;
    loop {
        let wait = match ensure_stream(&js, &config).await {
            Ok(status) => {
                let mismatches = match status {
                    StreamStatus::Created => {
                        tracing::info!(stream = %names.stream, "Created JetStream history stream");
                        Vec::new()
                    }
                    StreamStatus::Existing { mismatches } => mismatches,
                };
                let changed = last.as_ref() != Some(&mismatches);
                let fatal = report_mismatches("stream", &names.stream, &mismatches, changed);
                if fatal {
                    gate.set_unsafe();
                } else {
                    if changed && last.as_ref().is_some_and(|l| common::history::has_fatal(l)) {
                        tracing::info!(
                            stream = %names.stream,
                            "JetStream history stream is safe again; publishing resumes"
                        );
                    }
                    gate.set_open();
                }
                last = Some(mismatches);
                backoff = Duration::from_secs(1);
                recheck
            }
            Err(EnsureError::Misconfigured(e)) => {
                tracing::error!(
                    "JetStream history stream cannot be set up ({e}); history is retried in \
                     memory and will be lost once the queue is full. Live updates are unaffected"
                );
                Duration::from_secs(30)
            }
            Err(EnsureError::Transient(e)) => {
                tracing::warn!("JetStream history stream check failed, retrying: {e}");
                let w = backoff;
                backoff = next_backoff(backoff, Duration::from_secs(30));
                w
            }
        };
        tokio::time::sleep(jittered(wait)).await;
    }
}
