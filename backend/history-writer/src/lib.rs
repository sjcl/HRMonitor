//! History writer (`hrmonitor history-writer`, or part of `hrmonitor all`):
//! consumes the `HR_HISTORY` JetStream work queue through the shared durable
//! pull consumer `history-writer` and stores the rows in `heart_rate_records`.
//!
//! Any number of instances may run; they share the one durable consumer, so
//! each message goes to one of them at a time, independently of how many
//! ingest shards publish. Ordering between instances does not matter: rows
//! carry their `received_at_us` and the upsert keeps the latest-received one.
//!
//! Needs only `DATABASE_URL` and `NATS_URL` (plus the optional `HISTORY_*`
//! limits). A library only: the `hrmonitor` binary owns logging, metrics, the
//! admin listener and signals.

pub mod admin;
pub mod classify;
pub mod consumer;
pub mod dlq;
pub mod stats;
pub mod store;

use std::time::Duration;

use async_nats::jetstream;
use common::history::{
    EnsureError, HistoryNames, StreamSettings, StreamStatus, dlq_config, ensure_consumer,
    ensure_stream, jittered, next_backoff, report_mismatches, stream_config,
};
use tokio_util::sync::CancellationToken;

use consumer::{Writer, WriterConfig};
use store::PgStore;

/// Default pool size. The writer runs one statement at a time; the extra
/// connections cover the backoff ping and the aggregate refresh.
pub const DEFAULT_DB_MAX_CONNECTIONS: u32 = 3;

/// Upper bound on draining at shutdown: the statement in progress plus its
/// acks. Anything not acked by then is re-delivered after `AckWait`.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

pub async fn run(shutdown: CancellationToken) {
    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://hrmonitor:hrmonitor@localhost:5432/hrmonitor".into());
    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());
    let settings = StreamSettings::from_env();
    let db_connections = common::env::positive_u32_or(
        "HISTORY_WRITER_DB_MAX_CONNECTIONS",
        DEFAULT_DB_MAX_CONNECTIONS,
    );
    let config = WriterConfig {
        fetch_max_messages: common::env::positive_u32_or("HISTORY_WRITER_FETCH_MESSAGES", 32)
            as usize,
        ..WriterConfig::default()
    };
    tracing::info!(
        db_connections,
        fetch_max_messages = config.fetch_max_messages,
        max_rows = config.max_rows,
        "History writer settings"
    );

    // Lazy: a database that is down at startup only delays history (it stays
    // in JetStream), it does not crash the process.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(db_connections)
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy(&database_url)
        .expect("Invalid DATABASE_URL");

    let nats = common::history::connect_dedicated(&nats_url, "hrmonitor-history-writer").await;
    let js = jetstream::new(nats.clone());
    let names = HistoryNames::production();

    run_with(js, names, PgStore(pool), settings, config, shutdown).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), nats.flush()).await;
    tracing::info!("history-writer shut down gracefully");
}

/// Set up streams and the consumer (retrying until they exist or `shutdown`),
/// then consume until `shutdown`. Exposed for integration tests.
pub async fn run_with<S: store::RowStore>(
    js: jetstream::Context,
    names: HistoryNames,
    store: S,
    settings: StreamSettings,
    config: WriterConfig,
    shutdown: CancellationToken,
) {
    register_zero_series();
    let Some(consumer) = setup(&js, &names, &settings, &shutdown).await else {
        return;
    };
    let stats = tokio::spawn(stats::run(js.clone(), names.clone(), shutdown.clone()));
    let writer = Writer::new(store, js, names, config);
    let consume = tokio::spawn(writer.run(consumer, shutdown.clone()));
    shutdown.cancelled().await;
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, consume).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::error!("History writer task failed: {e}"),
        Err(_) => tracing::error!(
            timeout_secs = SHUTDOWN_TIMEOUT.as_secs(),
            "History writer did not drain in time; un-acked messages will be re-delivered"
        ),
    }
    stats.abort();
}

async fn setup(
    js: &jetstream::Context,
    names: &HistoryNames,
    settings: &StreamSettings,
    shutdown: &CancellationToken,
) -> Option<jetstream::consumer::PullConsumer> {
    let mut backoff = Duration::from_secs(1);
    loop {
        match try_setup(js, names, settings).await {
            Ok(consumer) => return Some(consumer),
            Err(EnsureError::Misconfigured(e)) => {
                tracing::error!("History JetStream setup is misconfigured, retrying: {e}");
                backoff = Duration::from_secs(30);
            }
            Err(EnsureError::Transient(e)) => {
                tracing::warn!("History JetStream setup failed, retrying: {e}");
            }
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            _ = tokio::time::sleep(jittered(backoff)) => {}
        }
        backoff = next_backoff(backoff, Duration::from_secs(30));
    }
}

async fn try_setup(
    js: &jetstream::Context,
    names: &HistoryNames,
    settings: &StreamSettings,
) -> Result<jetstream::consumer::PullConsumer, EnsureError> {
    for (kind_name, config) in [
        (&names.stream, stream_config(names, settings)),
        (&names.dlq_stream, dlq_config(names, settings)),
    ] {
        match ensure_stream(js, &config).await? {
            StreamStatus::Created => {
                tracing::info!(stream = %kind_name, "Created JetStream stream")
            }
            StreamStatus::Existing { mismatches } => {
                report_mismatches("stream", kind_name, &mismatches)
            }
        }
    }
    let (consumer, mismatches) = ensure_consumer(js, names).await?;
    report_mismatches("consumer", &names.consumer, &mismatches);
    tracing::info!(stream = %names.stream, consumer = %names.consumer, "History consumer ready");
    Ok(consumer)
}

/// Export the alerting series at 0 before anything happens, so a rule like
/// `pulsoid_history_writer_halted == 1` or `increase(..._dlq_published_total[5m]) > 0`
/// sees 0 (healthy) instead of "no data".
fn register_zero_series() {
    metrics::gauge!("pulsoid_history_writer_halted").set(0.0);
    metrics::gauge!("pulsoid_history_writer_backoff_seconds").set(0.0);
    for class in ["transient", "invalid_row", "systemic"] {
        metrics::counter!("pulsoid_history_flush_errors_total", "class" => class).increment(0);
    }
    for class in ["invalid_row", "invalid_message"] {
        metrics::counter!("pulsoid_history_dlq_published_total", "class" => class).increment(0);
    }
    metrics::counter!("pulsoid_history_aggregate_refresh_total", "result" => "error").increment(0);
    metrics::counter!("pulsoid_history_redelivered_total").increment(0);
}
