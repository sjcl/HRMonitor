mod batch_writer;
mod models;
mod worker;
mod worker_manager;

use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use batch_writer::{BatchConfig, BatchWriter, PgSink};
use common::messages::{ConnectionChangeCommand, subjects};
use common::nats_backoff::{INITIAL_BACKOFF, advance_backoff};
use common::signal::{shutdown_signal, spawn_critical_task};
use common::token_encryption::TokenEncryption;
use worker_manager::WorkerManager;

#[tokio::main]
async fn main() {
    common::telemetry::init_tracing("pulsoid_ingest=info");
    let metrics_handle = common::telemetry::install_metrics_recorder();

    // Internal-only `/metrics` + `/healthz` on :9090. Bound before anything
    // else so the Compose healthcheck sees the process as soon as it can.
    let admin_shutdown = CancellationToken::new();
    let admin =
        common::telemetry::serve_admin(metrics_handle, admin_shutdown.clone().cancelled_owned())
            .await;
    let admin_task = tokio::spawn(admin);

    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://hrmonitor:hrmonitor@localhost:5432/hrmonitor".into());

    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());

    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());

    // Load encryption key BEFORE opening external connections so a missing
    // or invalid key fails fast without touching the DB or NATS server.
    let encryption = Arc::new(TokenEncryption::from_env());

    // Connect to database
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&database_url)
        .await
        .expect("Failed to connect to database");

    tracing::info!("Connected to database");

    // Connect to NATS
    let nats = async_nats::connect(&nats_url)
        .await
        .expect("Failed to connect to NATS");

    tracing::info!("Connected to NATS at {nats_url}");

    // Redis for latest_bpm cache writes. Lazy: does not dial out, so Redis being
    // down cannot stop this service from starting, and the manager reconnects on
    // its own afterwards. The only failure left is a malformed URL.
    let redis_conn = common::redis_conn::connect_lazy(&redis_url).expect("Invalid REDIS_URL");

    // One history writer shared by every worker: rows of all users are
    // inserted together instead of one statement per frame.
    let (batch_writer, batch_sender) =
        BatchWriter::spawn(PgSink(pool.clone()), BatchConfig::default());

    // Create worker manager and start all active workers
    let worker_manager =
        WorkerManager::new(pool, nats.clone(), redis_conn, batch_sender, encryption);
    worker_manager.start_all_active().await;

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
    let _events_task = spawn_critical_task("Connection events subscriber", None, async move {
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
    let _reconcile_task = spawn_critical_task("Reconciliation task", None, async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            wm_reconcile.reconcile().await;
        }
    });

    shutdown_signal().await;
    tracing::info!("Received shutdown signal");

    // Stop all workers (abort + join each), so nothing new is queued...
    worker_manager.shutdown_all().await;

    // ...then write out what is still buffered (up to `max_delay` of history).
    batch_writer.flush_and_join().await;

    // Flush outbound NATS messages
    nats.flush().await.ok();

    admin_shutdown.cancel();
    let _ = admin_task.await;

    tracing::info!("pulsoid-ingest shut down gracefully");
}
