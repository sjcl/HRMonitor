//! The consume → store → ack loop.
//!
//! ```text
//! fetch ≤ 32 messages (waits ≤ 1 s) ─▶ decode + validate ─▶ group into ≤ 500 rows
//!   ─▶ insert_samples_multi ─▶ commit ─▶ [refresh heart_rate_1m for rows past the policy window]
//!   ─▶ dead-letter invalid rows (acked by JetStream) ─▶ ack the messages
//! ```
//!
//! * While a fetched batch is being processed, every message of it that is not
//!   acked / NAKed yet gets a progress ack (`+WPI`) every 10 s — not only the
//!   group in the statement, but also the groups still waiting, and during the
//!   aggregate refresh, row isolation and DLQ publishes. So a slow batch is not
//!   re-delivered to another writer after the 30 s `AckWait` while this one
//!   still works on it (which would only add duplicate load). Progress stops
//!   after `progress_max` (5 min): a batch stuck that long (e.g. a hung
//!   statement) is then left to `AckWait`, so another writer can take it.
//!
//! * A message is acked **only** after its rows are committed and its invalid
//!   rows (if any) are stored in the DLQ. Losing the ack after the commit just
//!   means a re-delivery, which the upsert turns into a no-op.
//! * Transient database errors delay-NAK the messages with exponential backoff
//!   (1 s → 30 s, jittered) and stop fetching: while the database stays down,
//!   the loop only pings it, so an outage does not become a NAK / re-delivery
//!   storm. Nothing is discarded; `max_deliver` is unlimited.
//! * SQLSTATE 22xxx / 23xxx are not trusted per batch: the failing message is
//!   split until single rows fail on their own; only those are dead-lettered,
//!   the rest is stored.
//! * Schema errors (42xxx) halt consumption (slowest backoff) and log loudly.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_nats::jetstream::{self, AckKind, consumer::PullConsumer};
use common::history::{
    DecodeError, HistoryBatch, HistoryNames, HistoryRow, decode, jittered, next_backoff,
    validate_row,
};
use common::time::{MICROS_PER_SEC, unix_now_micros, unix_now_secs};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::classify::{HistoryWriteError, classify, is_disk_full, sqlstate};
use crate::dlq::{self, DeadLetter, DeadLetterBody};
use crate::store::RowStore;

#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// Messages per fetch (each holds ≤ 100 rows from the publisher).
    pub fetch_max_messages: usize,
    /// How long a fetch waits for messages: the flush delay at low traffic.
    pub fetch_expires: Duration,
    /// Rows per statement.
    pub max_rows: usize,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// Send `+WPI` (in progress) this often for every fetched, not yet
    /// settled message while its batch is processed, so a slow batch does not
    /// outlive the 30 s `AckWait`.
    pub progress_interval: Duration,
    /// Stop sending progress for a batch after this long, so a batch stuck on
    /// this writer is eventually re-delivered elsewhere.
    pub progress_max: Duration,
    /// Retry interval of setup while JetStream or the stream / consumer
    /// configuration is unusable (an operator has to act).
    pub misconfigured_retry: Duration,
    /// How often the stream / consumer configuration is re-checked while
    /// consuming (a fatal difference stops consumption).
    pub config_recheck: Duration,
    /// How long a stop (shutdown, or a configuration turned unsafe) waits for
    /// the batch in hand before the consumer task is aborted.
    pub drain_timeout: Duration,
    /// Rows recorded longer ago than this are past the `heart_rate_1m`
    /// refresh policy's window (48 h, minus margin): their minutes are
    /// re-materialized explicitly after the commit, before the ack.
    pub aggregate_refresh_older_than: Duration,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            fetch_max_messages: 32,
            fetch_expires: Duration::from_secs(1),
            max_rows: 500,
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            progress_interval: Duration::from_secs(10),
            progress_max: Duration::from_secs(300),
            misconfigured_retry: Duration::from_secs(30),
            config_recheck: Duration::from_secs(60),
            drain_timeout: crate::SHUTDOWN_TIMEOUT,
            aggregate_refresh_older_than: Duration::from_secs(47 * 3600),
        }
    }
}

/// One fetched message, decoded.
struct Item {
    msg: jetstream::Message,
    /// Set once the message is acked or NAKed: no more progress acks.
    done: Arc<AtomicBool>,
    seq: u64,
    delivered: i64,
    batch_id: String,
    good: Vec<HistoryRow>,
    /// Rows to dead-letter: row, reason label, SQLSTATE.
    bad: Vec<(HistoryRow, String, Option<String>)>,
}

pub struct Writer<S> {
    pub store: S,
    /// For dead letters. May share the consumer's connection.
    pub js: jetstream::Context,
    pub names: HistoryNames,
    pub config: WriterConfig,
    backoff: Duration,
    failing: Option<HistoryWriteError>,
}

impl<S: RowStore> Writer<S> {
    pub fn new(
        store: S,
        js: jetstream::Context,
        names: HistoryNames,
        config: WriterConfig,
    ) -> Self {
        let backoff = config.backoff_initial;
        Self {
            store,
            js,
            names,
            config,
            backoff,
            failing: None,
        }
    }

    /// Consume until `shutdown`. A fetched batch is always processed to the
    /// end (bounded: ≤ `fetch_max_messages` messages); the caller bounds the
    /// whole shutdown with a timeout. Anything not acked is re-delivered after
    /// `AckWait`.
    pub async fn run(mut self, consumer: PullConsumer, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            if self.failing.is_some() {
                let wait = jittered(self.backoff);
                metrics::gauge!("pulsoid_history_writer_backoff_seconds").set(wait.as_secs_f64());
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(wait) => {}
                }
                // Database still down: keep backing off without touching the
                // stream. (Schema errors pass the ping and retry the insert.)
                if let Err(e) = self.store.ping().await {
                    tracing::warn!("History database still unreachable: {e}");
                    self.backoff = next_backoff(self.backoff, self.config.backoff_max);
                    continue;
                }
            }

            let fetch = consumer
                .batch()
                .max_messages(self.config.fetch_max_messages)
                .expires(self.config.fetch_expires)
                .messages();
            let mut batch = tokio::select! {
                _ = shutdown.cancelled() => break,
                b = fetch => match b {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!("History fetch failed: {e}");
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = tokio::time::sleep(jittered(self.config.backoff_initial)) => {}
                        }
                        continue;
                    }
                }
            };
            let mut msgs = Vec::new();
            while let Some(m) = batch.next().await {
                match m {
                    Ok(m) => msgs.push(m),
                    Err(e) => {
                        tracing::debug!("History fetch ended: {e}");
                        break;
                    }
                }
            }
            if msgs.is_empty() {
                continue;
            }
            match self.process(msgs).await {
                Ok(()) => {
                    if self.failing.take().is_some() {
                        tracing::info!("History writer recovered; storing again");
                        metrics::gauge!("pulsoid_history_writer_halted").set(0.0);
                        metrics::gauge!("pulsoid_history_writer_backoff_seconds").set(0.0);
                    }
                    self.backoff = self.config.backoff_initial;
                }
                Err(class) => {
                    if self.failing.is_some() {
                        self.backoff = next_backoff(self.backoff, self.config.backoff_max);
                    }
                    if class == HistoryWriteError::Systemic {
                        self.backoff = self.config.backoff_max;
                        metrics::gauge!("pulsoid_history_writer_halted").set(1.0);
                    }
                    self.failing = Some(class);
                }
            }
        }
        tracing::info!("History writer stopped fetching");
    }

    /// Store one fetched batch of messages. `Err` = stop and back off: every
    /// message not yet acked has been delay-NAKed.
    pub async fn process(
        &mut self,
        msgs: Vec<jetstream::Message>,
    ) -> Result<(), HistoryWriteError> {
        // Handles (cheap clones) of every fetched message with its "settled"
        // flag, for the progress keeper below.
        let tracked: Vec<(jetstream::Message, Arc<AtomicBool>)> = msgs
            .iter()
            .map(|m| (m.clone(), Arc::new(AtomicBool::new(false))))
            .collect();
        let flags: Vec<Arc<AtomicBool>> = tracked.iter().map(|(_, d)| d.clone()).collect();
        let (every, max) = (self.config.progress_interval, self.config.progress_max);
        tokio::select! {
            result = self.process_inner(msgs, flags) => result,
            _ = keep_in_progress(&tracked, every, max) => unreachable!("never resolves"),
        }
    }

    async fn process_inner(
        &mut self,
        msgs: Vec<jetstream::Message>,
        flags: Vec<Arc<AtomicBool>>,
    ) -> Result<(), HistoryWriteError> {
        let now = unix_now_secs();
        let mut items = Vec::with_capacity(msgs.len());
        for (msg, done) in msgs.into_iter().zip(flags) {
            let (seq, delivered) = match msg.info() {
                Ok(i) => (i.stream_sequence, i.delivered),
                Err(_) => (0, 1),
            };
            if delivered > 1 {
                metrics::counter!("pulsoid_history_redelivered_total").increment(1);
            }
            match decode(&msg.payload) {
                Ok(batch) => items.push(self.split_valid(msg, done, seq, delivered, batch, now)),
                Err(e) => {
                    self.dead_letter_message(msg, seq, delivered, e).await;
                    done.store(true, Ordering::Relaxed);
                }
            }
        }

        let mut pending: std::collections::VecDeque<Item> = items.into();
        let mut result = Ok(());
        while !pending.is_empty() {
            // Take messages until the next would push the statement past
            // `max_rows` (a message alone always fits: ≤ MAX_ROWS_PER_MESSAGE).
            let mut group = Vec::new();
            let mut rows = 0;
            while let Some(item) = pending.front() {
                if !group.is_empty() && rows + item.good.len() > self.config.max_rows {
                    break;
                }
                rows += item.good.len();
                group.push(pending.pop_front().expect("front exists"));
            }
            if let Err(class) = self.store_group(&mut group).await {
                let delay = jittered(self.backoff);
                for item in group.iter().chain(pending.iter()) {
                    nak(&item.msg, delay).await;
                    item.done.store(true, Ordering::Relaxed);
                }
                result = Err(class);
                break;
            }
            for item in group {
                self.finish(item).await;
            }
        }
        result
    }

    fn split_valid(
        &self,
        msg: jetstream::Message,
        done: Arc<AtomicBool>,
        seq: u64,
        delivered: i64,
        batch: HistoryBatch,
        now: i64,
    ) -> Item {
        let mut good = Vec::with_capacity(batch.rows.len());
        let mut bad = Vec::new();
        for row in batch.rows {
            match validate_row(&row, now) {
                Ok(()) => good.push(row),
                Err(reason) => bad.push((row, reason.to_string(), None)),
            }
        }
        Item {
            msg,
            done,
            seq,
            delivered,
            batch_id: batch.batch_id.to_string(),
            good,
            bad,
        }
    }

    /// Insert the group's valid rows; on a row-level error, isolate the bad
    /// rows (moved to each item's `bad`). `Err` = nothing more can be done now.
    async fn store_group(&mut self, group: &mut [Item]) -> Result<(), HistoryWriteError> {
        let rows: Vec<HistoryRow> = group.iter().flat_map(|i| i.good.iter().cloned()).collect();
        if rows.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        match self.store.insert(&rows).await {
            Ok(_) => {
                metrics::histogram!("pulsoid_history_flush_duration_seconds")
                    .record(started.elapsed().as_secs_f64());
                self.refresh_old(&rows).await?;
                self.stored(&rows);
                Ok(())
            }
            Err(e) => {
                let class = classify(&e);
                metrics::counter!("pulsoid_history_flush_errors_total", "class" => class.as_label())
                    .increment(1);
                match class {
                    HistoryWriteError::InvalidRow => {
                        tracing::warn!(
                            sqlstate = sqlstate(&e).as_deref().unwrap_or(""),
                            rows = rows.len(),
                            "History insert hit a data error; isolating the offending rows"
                        );
                        let mut stored = Vec::new();
                        for item in group.iter_mut() {
                            stored.extend(self.isolate(item).await?);
                        }
                        self.refresh_old(&stored).await?;
                        self.stored(&stored);
                        Ok(())
                    }
                    HistoryWriteError::Systemic => {
                        tracing::error!(
                            sqlstate = sqlstate(&e).as_deref().unwrap_or(""),
                            "History insert failed with a SCHEMA error; consumption is halted \
                             (messages are kept) until the database matches this build: {e}"
                        );
                        Err(class)
                    }
                    HistoryWriteError::Transient => {
                        if is_disk_full(&e) {
                            tracing::error!(
                                "History database is OUT OF DISK; history is kept in JetStream \
                                 and retried: {e}"
                            );
                        } else {
                            tracing::warn!(
                                rows = rows.len(),
                                retry_in_ms = self.backoff.as_millis() as u64,
                                "History insert failed; messages delay-NAKed for retry: {e}"
                            );
                        }
                        Err(class)
                    }
                }
            }
        }
    }

    /// Bisect `item.good` until every failing part is a single row that fails
    /// on its own with a data error. Returns the rows stored; moves the bad
    /// ones to `item.bad`. Bounded: at most `2n + 8` statements for n rows.
    async fn isolate(&self, item: &mut Item) -> Result<Vec<HistoryRow>, HistoryWriteError> {
        let rows = std::mem::take(&mut item.good);
        let budget = 2 * rows.len() + 8;
        let mut attempts = 0;
        let mut stack = vec![rows];
        let mut stored = Vec::new();
        while let Some(part) = stack.pop() {
            attempts += 1;
            if attempts > budget {
                tracing::warn!("History row isolation exceeded its budget; retrying later");
                // Put back what was not resolved, so a NAK re-delivers it.
                item.good = stack.into_iter().flatten().chain(part).collect();
                return Err(HistoryWriteError::Transient);
            }
            match self.store.insert(&part).await {
                Ok(_) => stored.extend(part),
                Err(e) => match classify(&e) {
                    HistoryWriteError::InvalidRow if part.len() == 1 => {
                        let code = sqlstate(&e);
                        let reason = format!("db_{}", code.as_deref().unwrap_or("unknown"));
                        item.bad
                            .push((part.into_iter().next().expect("one row"), reason, code));
                    }
                    HistoryWriteError::InvalidRow => {
                        let mut a = part;
                        let b = a.split_off(a.len() / 2);
                        stack.push(b);
                        stack.push(a);
                    }
                    class => {
                        item.good = stack.into_iter().flatten().chain(part).collect();
                        return Err(class);
                    }
                },
            }
        }
        Ok(stored)
    }

    /// Re-materialize `heart_rate_1m` for rows the refresh policy no longer
    /// covers. Failure is transient: the messages are NAKed and the
    /// re-delivery (a no-op insert) retries the refresh.
    async fn refresh_old(&self, rows: &[HistoryRow]) -> Result<(), HistoryWriteError> {
        let horizon = unix_now_secs() - self.config.aggregate_refresh_older_than.as_secs() as i64;
        let (min, max) = rows
            .iter()
            .filter(|r| r.recorded_at < horizon)
            .fold((i64::MAX, i64::MIN), |(lo, hi), r| {
                (lo.min(r.recorded_at), hi.max(r.recorded_at))
            });
        if min > max {
            return Ok(());
        }
        let from = min.div_euclid(60) * 60;
        let to = max.div_euclid(60) * 60 + 60;
        match self.store.refresh_aggregate(from, to).await {
            Ok(()) => {
                metrics::counter!("pulsoid_history_aggregate_refresh_total", "result" => "ok")
                    .increment(1);
                tracing::info!(
                    from,
                    to,
                    "Re-materialized heart_rate_1m for history older than the refresh policy"
                );
                Ok(())
            }
            Err(e) => {
                metrics::counter!("pulsoid_history_aggregate_refresh_total", "result" => "error")
                    .increment(1);
                tracing::error!("heart_rate_1m refresh for late history failed; retrying: {e}");
                Err(HistoryWriteError::Transient)
            }
        }
    }

    fn stored(&self, rows: &[HistoryRow]) {
        metrics::counter!("pulsoid_history_flush_rows_total").increment(rows.len() as u64);
        let now_us = unix_now_micros();
        let h = metrics::histogram!("pulsoid_history_persist_latency_seconds");
        for r in rows {
            h.record((now_us - r.received_at_us).max(0) as f64 / MICROS_PER_SEC as f64);
        }
    }

    /// Dead-letter the item's bad rows (if any), then ack it. If the dead
    /// letter cannot be stored the message is NAKed instead: its good rows
    /// are already committed, so the re-delivery only repeats the dead letter.
    async fn finish(&self, item: Item) {
        let done = item.done.clone();
        self.settle(item).await;
        done.store(true, Ordering::Relaxed);
    }

    async fn settle(&self, item: Item) {
        if !item.bad.is_empty() {
            let (reason, sqlstate) = (item.bad[0].1.clone(), item.bad[0].2.clone());
            let letter = DeadLetter {
                class: "invalid_row",
                reason: reason.clone(),
                sqlstate,
                orig_stream: self.names.stream.clone(),
                orig_seq: item.seq,
                batch_id: Some(item.batch_id.clone()),
                delivered: item.delivered,
                body: DeadLetterBody::Rows(HistoryBatch {
                    batch_id: item.batch_id.parse().unwrap_or_default(),
                    rows: item.bad.iter().map(|(r, _, _)| r.clone()).collect(),
                }),
            };
            if let Err(e) = dlq::publish(&self.js, &self.names, &letter).await {
                tracing::error!(
                    seq = item.seq,
                    "Could not dead-letter invalid history rows; keeping the message: {e}"
                );
                nak(
                    &item.msg,
                    jittered(self.backoff.max(self.config.backoff_initial)),
                )
                .await;
                return;
            }
            metrics::counter!("pulsoid_history_dlq_published_total", "class" => "invalid_row")
                .increment(1);
            metrics::counter!("pulsoid_history_dlq_rows_total").increment(item.bad.len() as u64);
            tracing::warn!(
                seq = item.seq,
                rows = item.bad.len(),
                reason,
                "Dead-lettered invalid history rows (the rest of the message was stored)"
            );
        }
        ack(&item.msg).await;
    }

    /// A message that is not a [`HistoryBatch`] at all: store it raw in the
    /// DLQ, then ack. Kept (NAKed) if the DLQ refuses it.
    async fn dead_letter_message(
        &self,
        msg: jetstream::Message,
        seq: u64,
        delivered: i64,
        err: DecodeError,
    ) {
        metrics::counter!("pulsoid_history_poison_messages_total", "reason" => err.as_label())
            .increment(1);
        let letter = DeadLetter {
            class: "invalid_message",
            reason: err.as_label().to_string(),
            sqlstate: None,
            orig_stream: self.names.stream.clone(),
            orig_seq: seq,
            batch_id: msg
                .headers
                .as_ref()
                .and_then(|h| h.get("Nats-Msg-Id"))
                .map(|v| v.to_string()),
            delivered,
            body: DeadLetterBody::Raw(msg.payload.clone()),
        };
        match dlq::publish(&self.js, &self.names, &letter).await {
            Ok(()) => {
                metrics::counter!("pulsoid_history_dlq_published_total", "class" => "invalid_message")
                    .increment(1);
                tracing::warn!(seq, "Dead-lettered an unreadable history message: {err}");
                ack(&msg).await;
            }
            Err(e) => {
                tracing::error!(
                    seq,
                    "Could not dead-letter an unreadable history message: {e}"
                );
                nak(
                    &msg,
                    jittered(self.backoff.max(self.config.backoff_initial)),
                )
                .await;
            }
        }
    }
}

/// Every `every`, tell JetStream that each message not settled yet is still
/// being worked on. Never resolves; after `max` it goes quiet (logging once)
/// so `AckWait` can hand a stuck batch to another writer.
async fn keep_in_progress(
    msgs: &[(jetstream::Message, Arc<AtomicBool>)],
    every: Duration,
    max: Duration,
) {
    let give_up = tokio::time::Instant::now() + max;
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if tokio::time::Instant::now() >= give_up {
            let unsettled = msgs
                .iter()
                .filter(|(_, d)| !d.load(Ordering::Relaxed))
                .count();
            tracing::warn!(
                unsettled,
                max_secs = max.as_secs(),
                "History batch still unfinished; no more progress acks, so its unsettled \
                 messages will be re-delivered after AckWait"
            );
            return std::future::pending().await;
        }
        for (m, done) in msgs {
            if done.load(Ordering::Relaxed) {
                continue;
            }
            if let Err(e) = m.ack_with(AckKind::Progress).await {
                metrics::counter!("pulsoid_history_ack_errors_total", "kind" => "progress")
                    .increment(1);
                tracing::debug!("progress ack failed: {e}");
            }
        }
    }
}

async fn ack(msg: &jetstream::Message) {
    // Plain ack: if it is lost, the message comes back after AckWait and the
    // upsert makes the repeat a no-op.
    if let Err(e) = msg.ack().await {
        metrics::counter!("pulsoid_history_ack_errors_total", "kind" => "ack").increment(1);
        tracing::debug!("history ack failed (will be re-delivered): {e}");
    }
}

async fn nak(msg: &jetstream::Message, delay: Duration) {
    // If the NAK is lost, AckWait re-delivers the message anyway.
    if let Err(e) = msg.ack_with(AckKind::Nak(Some(delay))).await {
        metrics::counter!("pulsoid_history_ack_errors_total", "kind" => "nak").increment(1);
        tracing::debug!("history NAK failed (AckWait will re-deliver): {e}");
    }
}
