//! Hands every Pulsoid worker's history rows to NATS JetStream (`hr.history.v1`).
//!
//! Replaces the old in-process `BatchWriter`, which wrote straight to the
//! database and discarded a batch after two failed attempts. Now the database
//! is history-writer's concern; this publisher only has to get rows into the
//! durable stream, and it never gives up on a batch that JetStream may still
//! accept.
//!
//! ```text
//! worker ──try_send──▶ bounded channel (4096 rows) ──▶ mini-batch (≤100 rows / 200 ms)
//!                                                       ──▶ ≤8 un-acked publishes ──▶ HR_HISTORY
//! ```
//!
//! * **Never blocks a worker.** [`HistorySender::enqueue`] is a `try_send`.
//!   Full channel → the row is dropped and counted
//!   (`pulsoid_history_queue_dropped_total`, `pulsoid_history_rows_lost_total`);
//!   the read loop, Ping/Pong and the live path carry on.
//! * **Bounded memory.** At most `capacity` rows queued + one batch being
//!   filled + `max_inflight` batches awaiting their publish ack. While every
//!   in-flight slot is busy (JetStream slow or down) the loop stops taking rows
//!   from the channel, so back-pressure ends at the channel, never in an
//!   unbounded buffer or in an unbounded number of tasks.
//! * **At-least-once into the stream.** A batch is serialized once, with a
//!   fixed `batch_id` as `Nats-Msg-Id`, and re-sent with the same bytes and id
//!   until JetStream acks it (exponential backoff with jitter). A re-send
//!   after a lost ack is dropped by the stream's duplicate window; beyond it,
//!   the database upsert makes it a no-op. Nothing in flight is discarded
//!   because of an error; only a batch too large for any message is split,
//!   and a single row too large to ever send is dropped and counted.
//! * **Bounded shutdown.** [`HistoryPublisher::close`] stops intake, drains the
//!   channel, publishes what is left and waits for acks up to
//!   `shutdown_timeout`; whatever is still un-acked then is logged and counted
//!   as lost (`reason="shutdown"`). It never waits for the database.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_nats::jetstream;
use async_nats::jetstream::context::PublishErrorKind;
use async_nats::jetstream::message::PublishMessage;
use bytes::Bytes;
use common::history::{HistoryBatch, HistoryRow, jittered, next_backoff};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct PublisherConfig {
    /// Rows that may wait in the channel for the publisher.
    pub capacity: usize,
    /// Rows per message (also the batch that is sealed at once).
    pub max_rows: usize,
    /// Seal a partial batch this long after its oldest row arrived.
    pub max_delay: Duration,
    /// Published batches whose ack has not arrived yet.
    pub max_inflight: usize,
    /// Wait for one publish ack before treating the attempt as failed.
    pub ack_timeout: Duration,
    /// First retry delay; doubled per failure up to `retry_max`, jittered.
    pub retry_initial: Duration,
    pub retry_max: Duration,
    /// How long [`HistoryPublisher::close`] waits for outstanding acks.
    pub shutdown_timeout: Duration,
}

impl Default for PublisherConfig {
    fn default() -> Self {
        Self {
            capacity: 4096,
            max_rows: 100,
            max_delay: Duration::from_millis(200),
            max_inflight: 8,
            ack_timeout: Duration::from_secs(2),
            retry_initial: Duration::from_millis(500),
            retry_max: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(15),
        }
    }
}

/// JetStream accepted the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishOk {
    /// The stream already held this `Nats-Msg-Id` (an earlier attempt landed).
    pub duplicate: bool,
}

/// Why one publish attempt failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishFailure {
    /// No ack in time, connection down, no stream (yet), back-pressure.
    /// Retried; the same `Nats-Msg-Id` makes a late success harmless.
    Transient(&'static str),
    /// The stream is at `max_bytes` (`DiscardNew`) or the server is out of
    /// storage. Retried more patiently; nothing stored is evicted.
    StreamFull,
    /// The message can never be accepted at this size. Split and retried.
    TooLarge,
    /// Anything else the server refused (permissions, a stream configured for
    /// other subjects, ...). Retried at the slowest rate: an operator must act,
    /// and the rows must not be thrown away meanwhile.
    Rejected(&'static str),
}

impl PublishFailure {
    fn label(&self) -> &'static str {
        match self {
            PublishFailure::Transient(l) | PublishFailure::Rejected(l) => l,
            PublishFailure::StreamFull => "stream_full",
            PublishFailure::TooLarge => "too_large",
        }
    }
}

/// Where sealed batches go. JetStream in production; a fake in tests.
pub trait HistorySink: Clone + Send + Sync + 'static {
    fn publish(
        &self,
        msg_id: String,
        payload: Bytes,
    ) -> impl Future<Output = Result<PublishOk, PublishFailure>> + Send;
}

/// Production [`HistorySink`]: publishes to `subject` on a dedicated
/// connection (see `common::history::connect_dedicated`) and waits for the
/// stream's ack.
#[derive(Clone)]
pub struct JetStreamSink {
    pub js: jetstream::Context,
    pub subject: String,
    pub ack_timeout: Duration,
}

impl HistorySink for JetStreamSink {
    async fn publish(&self, msg_id: String, payload: Bytes) -> Result<PublishOk, PublishFailure> {
        let publish = PublishMessage::build().payload(payload).message_id(msg_id);
        let ack_future = match tokio::time::timeout(
            self.ack_timeout,
            self.js.send_publish(self.subject.clone(), publish),
        )
        .await
        {
            Ok(Ok(f)) => f,
            Ok(Err(e)) => return Err(classify_publish_error(&e)),
            Err(_) => return Err(PublishFailure::Transient("timeout")),
        };
        match tokio::time::timeout(self.ack_timeout, ack_future).await {
            Ok(Ok(ack)) => Ok(PublishOk {
                duplicate: ack.duplicate,
            }),
            Ok(Err(e)) => Err(classify_publish_error(&e)),
            Err(_) => Err(PublishFailure::Transient("timeout")),
        }
    }
}

/// JetStream API codes seen when a `DiscardNew` stream or the server's file
/// store is full (verified against nats-server 2.15 in the integration
/// tests): 10077 "maximum bytes exceeded" comes back as a store failure;
/// 10047 / 10023 / 10002 are server- or account-level storage limits.
const FULL_CODES: [u64; 4] = [10077, 10047, 10023, 10002];
/// 10054: message larger than the stream's `max_message_size`.
const TOO_LARGE_CODE: u64 = 10054;

fn classify_publish_error(e: &jetstream::context::PublishError) -> PublishFailure {
    match e.kind() {
        PublishErrorKind::TimedOut => PublishFailure::Transient("timeout"),
        PublishErrorKind::BrokenPipe => PublishFailure::Transient("disconnected"),
        PublishErrorKind::StreamNotFound => PublishFailure::Transient("no_stream"),
        PublishErrorKind::MaxAckPending => PublishFailure::Transient("backpressure"),
        PublishErrorKind::MaxPayloadExceeded => PublishFailure::TooLarge,
        _ => {
            let code = std::error::Error::source(e)
                .and_then(|s| s.downcast_ref::<jetstream::Error>())
                .map(|api| api.error_code().0);
            match code {
                Some(c) if FULL_CODES.contains(&c) => PublishFailure::StreamFull,
                Some(TOO_LARGE_CODE) => PublishFailure::TooLarge,
                Some(_) => PublishFailure::Rejected("rejected"),
                None => PublishFailure::Transient("other"),
            }
        }
    }
}

/// Rows accepted by [`HistorySender::enqueue`] and not yet acked by JetStream
/// (or given up on): `pulsoid_history_queue_depth`.
#[derive(Default)]
struct Depth(AtomicUsize);

impl Depth {
    fn add(&self, n: usize) {
        let v = self.0.fetch_add(n, Ordering::Relaxed) + n;
        metrics::gauge!("pulsoid_history_queue_depth").set(v as f64);
    }
    fn sub(&self, n: usize) {
        let v = self.0.fetch_sub(n, Ordering::Relaxed).saturating_sub(n);
        metrics::gauge!("pulsoid_history_queue_depth").set(v as f64);
    }
    fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

/// Cheap, clonable handle the workers enqueue through.
#[derive(Clone)]
pub struct HistorySender {
    tx: mpsc::Sender<HistoryRow>,
    depth: Arc<Depth>,
    /// Set while rows are being dropped, so a sustained overload logs one
    /// warning, not one per row. Cleared by the next acked publish.
    dropping: Arc<AtomicBool>,
}

impl HistorySender {
    /// Hand a row to the publisher without waiting. `false` if it was dropped
    /// (channel full, or the publisher has stopped); that is counted as lost.
    pub fn enqueue(&self, row: HistoryRow) -> bool {
        match self.tx.try_send(row) {
            Ok(()) => {
                self.depth.add(1);
                true
            }
            Err(e) => {
                let reason = match e {
                    mpsc::error::TrySendError::Full(_) => "queue_full",
                    mpsc::error::TrySendError::Closed(_) => "queue_closed",
                };
                metrics::counter!("pulsoid_history_queue_dropped_total", "reason" => reason)
                    .increment(1);
                metrics::counter!("pulsoid_history_rows_lost_total", "reason" => reason)
                    .increment(1);
                if !self.dropping.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        reason,
                        "History queue rejected a row; heart-rate history is being LOST \
                         until the publisher catches up (live updates are unaffected)"
                    );
                }
                false
            }
        }
    }
}

/// Owns the publisher task.
pub struct HistoryPublisher {
    close: CancellationToken,
    task: JoinHandle<()>,
}

impl HistoryPublisher {
    pub fn spawn<S: HistorySink>(sink: S, config: PublisherConfig) -> (Self, HistorySender) {
        assert!(config.capacity > 0 && config.max_rows > 0 && config.max_inflight > 0);
        // Export the series before the first row: an alert on
        // `increase(pulsoid_history_rows_lost_total[5m])` or on the depth must
        // see 0, not "no data", while everything is healthy.
        metrics::gauge!("pulsoid_history_queue_depth").set(0.0);
        metrics::gauge!("pulsoid_history_publish_inflight").set(0.0);
        for reason in ["queue_full", "queue_closed", "too_large", "shutdown"] {
            metrics::counter!("pulsoid_history_rows_lost_total", "reason" => reason).increment(0);
        }
        let (tx, rx) = mpsc::channel(config.capacity);
        let depth = Arc::new(Depth::default());
        let dropping = Arc::new(AtomicBool::new(false));
        let close = CancellationToken::new();
        let task = tokio::spawn(run(
            sink,
            rx,
            config,
            close.clone(),
            depth.clone(),
            dropping.clone(),
        ));
        (
            Self { close, task },
            HistorySender {
                tx,
                depth,
                dropping,
            },
        )
    }

    /// Stop accepting rows, publish everything already queued, and wait (up
    /// to `shutdown_timeout`) for JetStream to ack it. Call after the workers
    /// are stopped, so nothing they produced is still on its way in.
    pub async fn close(self) {
        self.close.cancel();
        if let Err(e) = self.task.await {
            tracing::error!("History publisher task failed: {e}");
        }
    }
}

type InFlight = Pin<Box<dyn Future<Output = Done> + Send>>;

/// How a batch's publishing ended.
enum Done {
    Acked {
        rows: usize,
    },
    /// Must be split; carries the rows back.
    TooLarge(Vec<HistoryRow>),
}

struct Loop<S> {
    sink: S,
    config: PublisherConfig,
    depth: Arc<Depth>,
    dropping: Arc<AtomicBool>,
    pending: Vec<HistoryRow>,
    /// Sealed (split) batches waiting for an in-flight slot.
    ready: VecDeque<Vec<HistoryRow>>,
    inflight: FuturesUnordered<InFlight>,
}

impl<S: HistorySink> Loop<S> {
    fn has_slot(&self) -> bool {
        self.inflight.len() < self.config.max_inflight
    }

    /// Start publishing `rows` as one message.
    fn launch(&mut self, rows: Vec<HistoryRow>) {
        let batch = HistoryBatch::new(rows);
        let fut = publish_until_acked(self.sink.clone(), batch, self.config.clone());
        self.inflight.push(Box::pin(fut));
        metrics::gauge!("pulsoid_history_publish_inflight").set(self.inflight.len() as f64);
    }

    /// Move ready batches, then the pending one, into free slots.
    fn fill_slots(&mut self, seal_pending: bool) {
        while self.has_slot() {
            if let Some(rows) = self.ready.pop_front() {
                self.launch(rows);
            } else if seal_pending && !self.pending.is_empty() {
                let rows = std::mem::take(&mut self.pending);
                self.launch(rows);
            } else {
                break;
            }
        }
    }

    fn finished(&mut self, done: Done) {
        metrics::gauge!("pulsoid_history_publish_inflight").set(self.inflight.len() as f64);
        match done {
            Done::Acked { rows } => {
                self.depth.sub(rows);
                if self.dropping.swap(false, Ordering::Relaxed) {
                    tracing::info!("History publisher caught up; accepting rows again");
                }
            }
            Done::TooLarge(mut rows) if rows.len() > 1 => {
                let tail = rows.split_off(rows.len() / 2);
                self.ready.push_front(tail);
                self.ready.push_front(rows);
            }
            Done::TooLarge(rows) => {
                // One row that no message can carry: cannot happen with the
                // row format and limits in common::history, but never retry it
                // forever.
                metrics::counter!("pulsoid_history_rows_lost_total", "reason" => "too_large")
                    .increment(rows.len() as u64);
                self.depth.sub(rows.len());
                tracing::error!("Dropped a history row too large for any JetStream message");
            }
        }
    }
}

async fn run<S: HistorySink>(
    sink: S,
    mut rx: mpsc::Receiver<HistoryRow>,
    config: PublisherConfig,
    close: CancellationToken,
    depth: Arc<Depth>,
    dropping: Arc<AtomicBool>,
) {
    let mut lp = Loop {
        sink,
        pending: Vec::with_capacity(config.max_rows),
        config,
        depth,
        dropping,
        ready: VecDeque::new(),
        inflight: FuturesUnordered::new(),
    };
    // When the oldest pending row must be sealed by. `None` while empty.
    let mut deadline: Option<tokio::time::Instant> = None;

    loop {
        let room = lp.pending.len() < lp.config.max_rows && lp.ready.is_empty();
        let can_seal = lp.has_slot();
        tokio::select! {
            biased;
            _ = close.cancelled() => break,
            Some(done) = lp.inflight.next(), if !lp.inflight.is_empty() => {
                lp.finished(done);
                let full = lp.pending.len() >= lp.config.max_rows;
                lp.fill_slots(full);
            }
            _ = sleep_until(deadline), if can_seal => {
                lp.fill_slots(true);
            }
            row = rx.recv(), if room => match row {
                Some(row) => {
                    if lp.pending.is_empty() {
                        deadline = Some(tokio::time::Instant::now() + lp.config.max_delay);
                    }
                    lp.pending.push(row);
                    if lp.pending.len() >= lp.config.max_rows {
                        lp.fill_slots(true);
                    }
                }
                None => break,
            },
        }
        // A batch waiting for a slot keeps its (possibly past) deadline, so it
        // is sealed as soon as a slot frees up.
        if lp.pending.is_empty() {
            deadline = None;
        }
    }

    // Drain: refuse new rows, take what is queued, publish everything.
    rx.close();
    let started = Instant::now();
    let give_up = tokio::time::Instant::now() + lp.config.shutdown_timeout;
    let drained = async {
        loop {
            // Seal full batches as rows come out of the channel.
            while lp.pending.len() < lp.config.max_rows {
                match rx.try_recv() {
                    Ok(row) => lp.pending.push(row),
                    Err(_) => break,
                }
            }
            let channel_empty = rx.is_empty();
            let full = lp.pending.len() >= lp.config.max_rows;
            lp.fill_slots(full || channel_empty);
            if lp.inflight.is_empty() && lp.ready.is_empty() && lp.pending.is_empty() {
                if channel_empty {
                    break;
                }
                continue;
            }
            if let Some(done) = lp.inflight.next().await {
                lp.finished(done);
            }
        }
    };
    if tokio::time::timeout_at(give_up, drained).await.is_err() {
        let unpublished = lp.depth.get();
        let unacked_batches = lp.inflight.len() + lp.ready.len();
        metrics::counter!("pulsoid_history_rows_lost_total", "reason" => "shutdown")
            .increment(unpublished as u64);
        tracing::error!(
            unpublished_rows = unpublished,
            unacked_batches,
            timeout_secs = lp.config.shutdown_timeout.as_secs(),
            "History publisher shutdown timed out; rows not acked by JetStream are lost"
        );
    } else {
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "History publisher drained and stopped"
        );
    }
}

/// Resolves at `deadline`; never, while there is nothing buffered.
async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Publish one batch, retrying with the same id and bytes until it is acked
/// (or turns out to be too large to ever be accepted).
async fn publish_until_acked<S: HistorySink>(
    sink: S,
    batch: HistoryBatch,
    config: PublisherConfig,
) -> Done {
    let payload = Bytes::from(batch.encode());
    let msg_id = batch.batch_id.to_string();
    let rows = batch.rows.len();
    let mut backoff = config.retry_initial;
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        let started = Instant::now();
        match sink.publish(msg_id.clone(), payload.clone()).await {
            Ok(ok) => {
                metrics::histogram!("pulsoid_history_publish_ack_seconds")
                    .record(started.elapsed().as_secs_f64());
                let result = if ok.duplicate { "duplicate" } else { "stored" };
                metrics::counter!("pulsoid_history_publish_total", "result" => result).increment(1);
                if attempt > 1 {
                    tracing::info!(rows, attempt, "History batch published after retrying");
                }
                return Done::Acked { rows };
            }
            Err(PublishFailure::TooLarge) => {
                metrics::counter!("pulsoid_history_publish_errors_total", "reason" => "too_large")
                    .increment(1);
                tracing::warn!(rows, "History batch too large for one message; splitting");
                return Done::TooLarge(batch.rows);
            }
            Err(failure) => {
                metrics::counter!(
                    "pulsoid_history_publish_errors_total",
                    "reason" => failure.label()
                )
                .increment(1);
                // Full or refused streams do not recover in a second.
                let floor = match failure {
                    PublishFailure::Transient(_) => Duration::ZERO,
                    _ => config.retry_max / 3,
                };
                let wait = jittered(backoff.max(floor));
                // First failure and then every tenth: enough to see an outage
                // without a line per batch per second.
                if attempt == 1 || attempt.is_multiple_of(10) {
                    match failure {
                        PublishFailure::StreamFull => tracing::error!(
                            rows,
                            attempt,
                            retry_in_ms = wait.as_millis() as u64,
                            "JetStream history stream is FULL; publishes are refused until \
                             history-writer drains it (rows are kept and retried)"
                        ),
                        PublishFailure::Rejected(_) => tracing::error!(
                            rows,
                            attempt,
                            retry_in_ms = wait.as_millis() as u64,
                            "JetStream refused a history batch; check the stream configuration \
                             (rows are kept and retried)"
                        ),
                        _ => tracing::warn!(
                            rows,
                            attempt,
                            reason = failure.label(),
                            retry_in_ms = wait.as_millis() as u64,
                            "History batch publish failed; retrying with the same Nats-Msg-Id"
                        ),
                    }
                }
                tokio::time::sleep(wait).await;
                backoff = next_backoff(backoff, config.retry_max);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn row(user: &str, t: i64) -> HistoryRow {
        HistoryRow {
            user_id: user.into(),
            recorded_at: t,
            received_at_us: t * 1_000_000,
            bpm: 60,
        }
    }

    /// Records each accepted message; fails the first `fail` attempts of
    /// every message with `failure`, or hangs while `hang` is set.
    #[derive(Clone, Default)]
    struct FakeSink {
        accepted: Arc<Mutex<Vec<(String, HistoryBatch)>>>,
        attempts: Arc<Mutex<HashMap<String, u32>>>,
        fail: u32,
        failure: Option<PublishFailure>,
        hang: Arc<AtomicBool>,
        max_rows: Option<usize>,
    }

    impl FakeSink {
        fn batches(&self) -> Vec<HistoryBatch> {
            self.accepted
                .lock()
                .unwrap()
                .iter()
                .map(|(_, b)| b.clone())
                .collect()
        }
        fn rows(&self) -> usize {
            self.batches().iter().map(|b| b.rows.len()).sum()
        }
        fn attempts(&self) -> Vec<u32> {
            self.attempts.lock().unwrap().values().copied().collect()
        }
    }

    impl HistorySink for FakeSink {
        async fn publish(
            &self,
            msg_id: String,
            payload: Bytes,
        ) -> Result<PublishOk, PublishFailure> {
            while self.hang.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let batch = common::history::decode(&payload).unwrap();
            assert_eq!(
                batch.batch_id.to_string(),
                msg_id,
                "Nats-Msg-Id is the batch id"
            );
            let n = {
                let mut a = self.attempts.lock().unwrap();
                let n = a.entry(msg_id.clone()).or_default();
                *n += 1;
                *n
            };
            if let Some(max) = self.max_rows
                && batch.rows.len() > max
            {
                return Err(PublishFailure::TooLarge);
            }
            if n <= self.fail {
                return Err(self.failure.clone().unwrap());
            }
            let mut acc = self.accepted.lock().unwrap();
            let duplicate = acc.iter().any(|(id, _)| *id == msg_id);
            if !duplicate {
                acc.push((msg_id, batch));
            }
            Ok(PublishOk { duplicate })
        }
    }

    fn config() -> PublisherConfig {
        PublisherConfig {
            capacity: 64,
            max_rows: 3,
            max_delay: Duration::from_millis(200),
            max_inflight: 2,
            ack_timeout: Duration::from_secs(2),
            retry_initial: Duration::from_millis(100),
            retry_max: Duration::from_secs(3),
            shutdown_timeout: Duration::from_secs(5),
        }
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn publishes_a_full_batch_at_once() {
        let sink = FakeSink::default();
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), config());
        for t in 0..3 {
            assert!(tx.enqueue(row("a", t)));
        }
        settle().await;
        assert_eq!(sink.batches().len(), 1);
        assert_eq!(sink.batches()[0].rows.len(), 3);
        assert_eq!(tx.depth.get(), 0, "acked rows leave the depth gauge");
        p.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn publishes_a_partial_batch_after_max_delay() {
        let sink = FakeSink::default();
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), config());
        tx.enqueue(row("a", 1));
        settle().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        settle().await;
        assert!(sink.batches().is_empty(), "sealed before max_delay");
        // A later row does not push the deadline back.
        tx.enqueue(row("b", 1));
        settle().await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        settle().await;
        assert_eq!(sink.batches().len(), 1);
        assert_eq!(sink.batches()[0].rows, vec![row("a", 1), row("b", 1)]);
        p.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn failed_publishes_are_retried_with_the_same_id_and_bytes() {
        let sink = FakeSink {
            fail: 3,
            failure: Some(PublishFailure::Transient("timeout")),
            ..Default::default()
        };
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), config());
        for t in 0..3 {
            tx.enqueue(row("a", t));
        }
        settle().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        settle().await;
        // One message id, four attempts, stored once.
        assert_eq!(sink.attempts(), vec![4]);
        assert_eq!(sink.rows(), 3);
        p.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_stream_is_retried_not_discarded() {
        let sink = FakeSink {
            fail: 5,
            failure: Some(PublishFailure::StreamFull),
            ..Default::default()
        };
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), config());
        for t in 0..3 {
            tx.enqueue(row("a", t));
        }
        settle().await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        settle().await;
        assert_eq!(sink.rows(), 3);
        p.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_batches_are_split() {
        let sink = FakeSink {
            max_rows: Some(1),
            ..Default::default()
        };
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), config());
        for t in 0..3 {
            tx.enqueue(row("a", t));
        }
        settle().await;
        p.close().await;
        assert_eq!(sink.rows(), 3);
        assert!(sink.batches().iter().all(|b| b.rows.len() == 1));
    }

    #[tokio::test(start_paused = true)]
    async fn inflight_is_bounded_and_backpressure_reaches_the_channel() {
        let sink = FakeSink::default();
        sink.hang.store(true, Ordering::Relaxed);
        let cfg = PublisherConfig {
            capacity: 4,
            ..config()
        };
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), cfg);
        // 2 in-flight batches × 3 rows + 3 pending + 4 in the channel = 13
        // rows accepted, then the channel is full and rows are dropped.
        let mut accepted = 0;
        for t in 0..40 {
            if tx.enqueue(row("a", t)) {
                accepted += 1;
            }
            settle().await;
        }
        assert_eq!(accepted, 13);
        assert!(tx.dropping.load(Ordering::Relaxed));
        assert_eq!(tx.depth.get(), 13);
        // JetStream comes back: everything accepted is published, nothing lost.
        sink.hang.store(false, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(sink.rows(), 13);
        assert!(
            !tx.dropping.load(Ordering::Relaxed),
            "re-armed after an ack"
        );
        p.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn close_publishes_everything_queued() {
        let sink = FakeSink::default();
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), config());
        for t in 0..10 {
            tx.enqueue(row("a", t));
        }
        p.close().await;
        assert_eq!(sink.rows(), 10);
        assert!(sink.batches().iter().all(|b| b.rows.len() <= 3));
        assert!(
            !tx.enqueue(row("a", 99)),
            "a stopped publisher refuses rows"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn close_gives_up_after_the_timeout() {
        let sink = FakeSink::default();
        sink.hang.store(true, Ordering::Relaxed);
        let (p, tx) = HistoryPublisher::spawn(sink.clone(), config());
        for t in 0..5 {
            tx.enqueue(row("a", t));
        }
        let started = tokio::time::Instant::now();
        p.close().await;
        assert_eq!(started.elapsed(), Duration::from_secs(5));
        assert_eq!(sink.rows(), 0);
    }
}
