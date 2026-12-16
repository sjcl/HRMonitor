//! Periodic JetStream state → gauges. One management call per object per
//! interval, never per heart-rate sample.
//!
//! These gauges describe the *stream*, not this process: every history-writer
//! instance reports the same values, so aggregate them with `max()` across
//! instances, never `sum()`.
//!
//! * `pulsoid_history_pending_messages` — stored, not yet delivered to any
//!   writer (consumer `num_pending`).
//! * `pulsoid_history_ack_pending_messages` — delivered, awaiting ack
//!   (`num_ack_pending`); includes delay-NAKed messages waiting to come back.
//! * `pulsoid_history_oldest_pending_seconds` — age of the oldest message
//!   still in the work queue (acked messages are removed, so the stream's
//!   first message is the oldest unprocessed one). Measured from when
//!   JetStream stored it; compare with `HISTORY_STREAM_MAX_AGE_SECS`.
//! * `pulsoid_history_stream_bytes` / `_messages` / `_max_bytes`, and
//!   `pulsoid_history_dlq_messages` / `_bytes`.

use std::time::{Duration, SystemTime};

use async_nats::jetstream;
use common::history::HistoryNames;
use tokio_util::sync::CancellationToken;

pub const STATS_INTERVAL: Duration = Duration::from_secs(15);

pub async fn run(js: jetstream::Context, names: HistoryNames, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(STATS_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        if let Err(e) = sample(&js, &names).await {
            tracing::debug!("History stream stats unavailable: {e}");
        }
    }
}

async fn sample(js: &jetstream::Context, names: &HistoryNames) -> Result<(), String> {
    let mut stream = js
        .get_stream(&names.stream)
        .await
        .map_err(|e| e.to_string())?;
    let info = stream.info().await.map_err(|e| e.to_string())?;
    let state = &info.state;
    metrics::gauge!("pulsoid_history_stream_messages").set(state.messages as f64);
    metrics::gauge!("pulsoid_history_stream_bytes").set(state.bytes as f64);
    metrics::gauge!("pulsoid_history_stream_max_bytes").set(info.config.max_bytes as f64);
    metrics::gauge!("pulsoid_history_stream_max_age_seconds")
        .set(info.config.max_age.as_secs_f64());
    let oldest = if state.messages > 0 {
        let first: SystemTime = state.first_timestamp.into();
        SystemTime::now()
            .duration_since(first)
            .unwrap_or_default()
            .as_secs_f64()
    } else {
        0.0
    };
    metrics::gauge!("pulsoid_history_oldest_pending_seconds").set(oldest);

    let mut consumer = stream
        .get_consumer::<jetstream::consumer::pull::Config>(&names.consumer)
        .await
        .map_err(|e| e.to_string())?;
    let c = consumer.info().await.map_err(|e| e.to_string())?;
    metrics::gauge!("pulsoid_history_pending_messages").set(c.num_pending as f64);
    metrics::gauge!("pulsoid_history_ack_pending_messages").set(c.num_ack_pending as f64);

    if let Ok(mut dlq) = js.get_stream(&names.dlq_stream).await
        && let Ok(info) = dlq.info().await
    {
        metrics::gauge!("pulsoid_history_dlq_messages").set(info.state.messages as f64);
        metrics::gauge!("pulsoid_history_dlq_bytes").set(info.state.bytes as f64);
    }
    Ok(())
}
