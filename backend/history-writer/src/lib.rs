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
    EnsureError, HistoryNames, StreamKind, StreamSettings, StreamStatus, dlq_config,
    ensure_consumer, ensure_stream, jittered, next_backoff, report_mismatches, stream_config,
};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use consumer::{Writer, WriterConfig};
use store::PgStore;

/// Default pool size. The writer runs one statement at a time; the extra
/// connections cover the backoff ping and the aggregate refresh.
pub const DEFAULT_DB_MAX_CONNECTIONS: u32 = 3;

/// Default upper bound on draining when the consumer is stopped: the
/// statement in progress plus its acks. The consumer task is then aborted;
/// anything not acked is re-delivered after `AckWait`.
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

/// Set up streams and the consumer (retrying until they exist and are safe to
/// use, or `shutdown`), then consume until `shutdown`. Exposed for
/// integration tests.
///
/// Supervised: the consumer runs in a task of its own, and this function
/// watches it alongside `shutdown`. If the task panics or returns on its own,
/// it is logged, counted (`pulsoid_history_writer_restarts_total`) and
/// restarted after a backoff (1 s → 60 s, reset after 5 minutes of healthy
/// running), so a crashed consumer cannot leave the role looking healthy
/// while the JetStream backlog grows. Messages it had not acked are
/// re-delivered after `AckWait`. If a re-check finds a fatal configuration
/// difference, consumption stops (drained like a shutdown) and setup waits
/// until an operator has fixed it.
pub async fn run_with<S: store::RowStore>(
    js: jetstream::Context,
    names: HistoryNames,
    store: S,
    settings: StreamSettings,
    config: WriterConfig,
    shutdown: CancellationToken,
) {
    register_zero_series();
    let mut stats = tokio::spawn(supervise_stats(js.clone(), names.clone(), shutdown.clone()));
    let mut restart_backoff = Duration::from_secs(1);
    loop {
        let Some(consumer) = setup(&js, &names, &settings, &config, &shutdown).await else {
            break;
        };
        let run_token = shutdown.child_token();
        let writer = Writer::new(store.clone(), js.clone(), names.clone(), config.clone());
        let mut consume = tokio::spawn(writer.run(consumer, run_token.clone()));
        let started = std::time::Instant::now();

        let ended = tokio::select! {
            _ = shutdown.cancelled() => None,
            reason = until_unsafe(&js, &names, &settings, config.config_recheck) => {
                tracing::error!(
                    "History consumption stopped: {reason}. It resumes once the configuration \
                     is fixed"
                );
                run_token.cancel();
                None
            }
            result = &mut consume => Some(result),
        };
        let Some(result) = ended else {
            // Shutdown or unsafe configuration: let the consumer finish the
            // batch in hand and ack what it committed.
            // Keep the handle: dropping a `JoinHandle` detaches the task, and
            // a detached consumer could still be writing when the next one
            // starts (after the configuration is fixed).
            match tokio::time::timeout(config.drain_timeout, &mut consume).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!("History writer task failed while stopping: {e}"),
                Err(_) => {
                    tracing::error!(
                        timeout_ms = config.drain_timeout.as_millis() as u64,
                        "History writer did not drain in time; aborting it. Un-acked messages \
                         will be re-delivered"
                    );
                    consume.abort();
                    // Wait until the task is really gone (cancelled at its
                    // next await point) before a new consumer may start.
                    let _ = consume.await;
                }
            }
            if shutdown.is_cancelled() {
                break;
            }
            continue;
        };

        // The consumer ended although nothing asked it to.
        let reason = match &result {
            Ok(()) => "exited",
            Err(e) if e.is_panic() => "panic",
            Err(_) => "cancelled",
        };
        metrics::counter!("pulsoid_history_writer_restarts_total", "reason" => reason).increment(1);
        if started.elapsed() > Duration::from_secs(300) {
            restart_backoff = Duration::from_secs(1);
        }
        match result {
            Ok(()) => tracing::error!(
                restart_in_ms = restart_backoff.as_millis() as u64,
                "History writer stopped unexpectedly; restarting it"
            ),
            Err(e) => tracing::error!(
                restart_in_ms = restart_backoff.as_millis() as u64,
                "History writer task failed ({e}); restarting it. Un-acked messages are \
                 re-delivered"
            ),
        }
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(jittered(restart_backoff)) => {}
        }
        restart_backoff = next_backoff(restart_backoff, Duration::from_secs(60));
    }
    // `shutdown` is cancelled: the poller returns at its next tick. Wait for
    // it rather than abort the supervisor, which would detach the poller.
    if tokio::time::timeout(Duration::from_secs(5), &mut stats)
        .await
        .is_err()
    {
        stats.abort();
        let _ = stats.await;
    }
}

/// Keep the stream gauges alive: restart the poller if it ever fails.
async fn supervise_stats(js: jetstream::Context, names: HistoryNames, shutdown: CancellationToken) {
    loop {
        // Aborted together with the supervisor (a plain `JoinHandle` would
        // detach the poller instead).
        let task = AbortOnDropHandle::new(tokio::spawn(stats::run(
            js.clone(),
            names.clone(),
            shutdown.clone(),
        )));
        match task.await {
            Ok(()) => return,
            Err(e) => {
                tracing::error!("History stream stats task failed; restarting it: {e}");
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        }
    }
}

/// Resolves (with a description) once a periodic re-check (every `every`,
/// `WriterConfig::config_recheck`) finds a fatal configuration difference.
/// Transient check failures are ignored.
async fn until_unsafe(
    js: &jetstream::Context,
    names: &HistoryNames,
    settings: &StreamSettings,
    every: Duration,
) -> String {
    loop {
        tokio::time::sleep(jittered(every)).await;
        if let Err(EnsureError::Misconfigured(reason)) = check(js, names, settings, false).await {
            return reason;
        }
    }
}

async fn setup(
    js: &jetstream::Context,
    names: &HistoryNames,
    settings: &StreamSettings,
    config: &WriterConfig,
    shutdown: &CancellationToken,
) -> Option<jetstream::consumer::PullConsumer> {
    let mut backoff = Duration::from_secs(1);
    // Log the details on the first attempt and every 10th after it, so a
    // stream that stays misconfigured for hours does not flood the logs.
    let mut attempt: u32 = 0;
    loop {
        let log = attempt.is_multiple_of(10);
        attempt = attempt.wrapping_add(1);
        match check(js, names, settings, log).await {
            Ok(consumer) => {
                tracing::info!(
                    stream = %names.stream,
                    consumer = %names.consumer,
                    "History consumer ready"
                );
                return Some(consumer);
            }
            Err(EnsureError::Misconfigured(e)) => {
                if log {
                    tracing::error!("History JetStream setup is misconfigured, retrying: {e}");
                }
                backoff = config.misconfigured_retry;
            }
            Err(EnsureError::Transient(e)) => {
                tracing::warn!("History JetStream setup failed, retrying: {e}");
            }
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            _ = tokio::time::sleep(jittered(backoff)) => {}
        }
        backoff = next_backoff(backoff, config.misconfigured_retry);
    }
}

/// Create what is missing and compare what exists. A fatal difference in any
/// of the three objects is `Misconfigured`: the consumer is not used.
async fn check(
    js: &jetstream::Context,
    names: &HistoryNames,
    settings: &StreamSettings,
    log: bool,
) -> Result<jetstream::consumer::PullConsumer, EnsureError> {
    let mut fatal = Vec::new();
    for config in [stream_config(names, settings), dlq_config(names, settings)] {
        let kind = StreamKind::of(&config);
        let mismatches = match ensure_stream(js, &config).await? {
            StreamStatus::Created => {
                tracing::info!(stream = %config.name, "Created JetStream stream");
                Vec::new()
            }
            StreamStatus::Existing { mismatches } => mismatches,
        };
        if report_mismatches(kind.label(), &config.name, &mismatches, log) {
            fatal.push(format!("{} {}", kind.label(), config.name));
        }
    }
    if !fatal.is_empty() {
        // The consumer is not even looked at: a fixed stream comes first.
        return Err(EnsureError::Misconfigured(format!(
            "unsafe configuration of {}",
            fatal.join(", ")
        )));
    }
    let (consumer, mismatches) = ensure_consumer(js, names).await?;
    if report_mismatches("consumer", &names.consumer, &mismatches, log) {
        return Err(EnsureError::Misconfigured(format!(
            "unsafe configuration of consumer {}",
            names.consumer
        )));
    }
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
    for reason in ["panic", "exited", "cancelled"] {
        metrics::counter!("pulsoid_history_writer_restarts_total", "reason" => reason).increment(0);
    }
}
