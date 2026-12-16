//! Shared, batched history writer for every Pulsoid worker.
//!
//! Workers used to insert each 1 Hz frame in its own statement, so the DB saw
//! one round-trip per user per second through a 5-connection pool. Now a
//! worker does the live path itself (`latest_bpm` + `hr.received`, latency
//! unchanged) and hands the history row to this writer, which inserts rows of
//! all users together with [`insert_samples_multi`].
//!
//! * **Never blocks a worker.** [`BatchSender::enqueue`] is a `try_send` on a
//!   bounded channel. When the channel is full (the DB is slower than the
//!   incoming rate), the row is dropped and counted in
//!   `pulsoid_batch_dropped_total`, so a worker's read loop and Ping/Pong keep
//!   running whatever the database does.
//! * **Bounded latency.** A batch is flushed at [`BatchConfig::max_rows`] rows,
//!   or [`BatchConfig::max_delay`] after its oldest row arrived, whichever
//!   comes first.
//! * **Bounded memory.** A failed insert is retried [`BatchConfig::retries`]
//!   times with short backoff, then the batch is discarded and counted in
//!   `pulsoid_batch_flush_errors_total`. Retrying forever would let the buffer
//!   grow without limit during a DB outage.
//! * **Nothing buffered is lost on shutdown.** [`BatchWriter::flush_and_join`]
//!   stops intake, drains the channel and flushes what is left.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::ingest::{HistoryRow, insert_samples_multi};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct BatchConfig {
    /// Channel capacity: rows that may wait for the writer.
    pub capacity: usize,
    /// Flush as soon as this many rows are buffered (also the largest
    /// statement ever sent).
    pub max_rows: usize,
    /// Flush at the latest this long after the oldest buffered row arrived.
    pub max_delay: Duration,
    /// Extra attempts after a failed insert, before the batch is discarded.
    pub retries: u32,
    /// Wait before the first retry; doubled for each further one.
    pub retry_backoff: Duration,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            capacity: 4096,
            max_rows: 500,
            max_delay: Duration::from_secs(5),
            retries: 2,
            retry_backoff: Duration::from_millis(200),
        }
    }
}

/// Where history rows go. Abstracted so the writer loop can be tested
/// without a database.
pub trait RowSink: Send + 'static {
    fn insert(
        &mut self,
        rows: &[HistoryRow],
    ) -> impl Future<Output = Result<u64, sqlx::Error>> + Send;
}

/// Production [`RowSink`].
pub struct PgSink(pub PgPool);

impl RowSink for PgSink {
    async fn insert(&mut self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
        insert_samples_multi(&self.0, rows).await
    }
}

/// Cheap, clonable handle the workers enqueue through.
#[derive(Clone)]
pub struct BatchSender {
    tx: mpsc::Sender<HistoryRow>,
    /// Set while rows are being dropped, so a sustained overload logs one
    /// warning instead of one per row. Cleared by the next successful flush.
    dropping: Arc<AtomicBool>,
}

impl BatchSender {
    /// Hand a row to the writer without waiting. Returns `false` if it was
    /// dropped (channel full, or the writer has stopped).
    pub fn enqueue(&self, row: HistoryRow) -> bool {
        match self.tx.try_send(row) {
            Ok(()) => true,
            Err(e) => {
                let reason = match e {
                    mpsc::error::TrySendError::Full(_) => "full",
                    mpsc::error::TrySendError::Closed(_) => "closed",
                };
                metrics::counter!("pulsoid_batch_dropped_total", "reason" => reason).increment(1);
                if !self.dropping.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        reason,
                        "History batch queue rejected a row; dropping heart-rate history \
                         until the writer catches up (live updates are unaffected)"
                    );
                }
                false
            }
        }
    }
}

/// Owns the writer task.
pub struct BatchWriter {
    close: CancellationToken,
    task: JoinHandle<()>,
}

impl BatchWriter {
    pub fn spawn<S: RowSink>(sink: S, config: BatchConfig) -> (Self, BatchSender) {
        assert!(config.capacity > 0 && config.max_rows > 0);
        let (tx, rx) = mpsc::channel(config.capacity);
        let dropping = Arc::new(AtomicBool::new(false));
        let close = CancellationToken::new();
        let task = tokio::spawn(run(sink, rx, config, close.clone(), dropping.clone()));
        (Self { close, task }, BatchSender { tx, dropping })
    }

    /// Stop accepting rows, flush everything already queued, and wait for the
    /// writer to finish. Call after the workers are stopped, so nothing they
    /// produced is still on its way in.
    pub async fn flush_and_join(self) {
        self.close.cancel();
        if let Err(e) = self.task.await {
            tracing::error!("History batch writer task failed: {e}");
        }
    }
}

async fn run<S: RowSink>(
    mut sink: S,
    mut rx: mpsc::Receiver<HistoryRow>,
    config: BatchConfig,
    close: CancellationToken,
    dropping: Arc<AtomicBool>,
) {
    let mut buf: Vec<HistoryRow> = Vec::with_capacity(config.max_rows);
    // When the oldest buffered row must be flushed by. `None` while empty.
    let mut deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            _ = close.cancelled() => break,
            // Before `recv`, so a steady trickle of rows can never starve it.
            _ = sleep_until(deadline) => {
                flush(&mut sink, &mut buf, &config, &dropping).await;
                deadline = None;
            }
            row = rx.recv() => match row {
                Some(row) => {
                    if buf.is_empty() {
                        deadline = Some(tokio::time::Instant::now() + config.max_delay);
                    }
                    buf.push(row);
                    if buf.len() >= config.max_rows {
                        flush(&mut sink, &mut buf, &config, &dropping).await;
                        deadline = None;
                    }
                }
                // Every sender dropped: nothing more can arrive.
                None => break,
            },
        }
    }

    // Drain: refuse new rows, then take whatever is already queued. `recv`
    // keeps yielding buffered rows after `close` and returns `None` once
    // they are gone.
    rx.close();
    while let Some(row) = rx.recv().await {
        buf.push(row);
        if buf.len() >= config.max_rows {
            flush(&mut sink, &mut buf, &config, &dropping).await;
        }
    }
    flush(&mut sink, &mut buf, &config, &dropping).await;
    tracing::info!("History batch writer flushed and stopped");
}

/// Resolves at `deadline`; never, while there is nothing buffered.
async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Insert `buf` (then clear it), retrying a few times before giving up.
async fn flush<S: RowSink>(
    sink: &mut S,
    buf: &mut Vec<HistoryRow>,
    config: &BatchConfig,
    dropping: &AtomicBool,
) {
    if buf.is_empty() {
        return;
    }
    let started = Instant::now();
    let mut backoff = config.retry_backoff;
    let mut attempt = 0u32;
    loop {
        match sink.insert(buf).await {
            Ok(_) => {
                metrics::counter!("pulsoid_batch_rows_written_total").increment(buf.len() as u64);
                metrics::histogram!("pulsoid_batch_flush_duration_seconds")
                    .record(started.elapsed().as_secs_f64());
                if dropping.swap(false, Ordering::Relaxed) {
                    tracing::info!("History batch writer caught up; accepting rows again");
                }
                break;
            }
            Err(e) if attempt < config.retries => {
                attempt += 1;
                tracing::warn!(
                    rows = buf.len(),
                    attempt,
                    retry_in_ms = backoff.as_millis() as u64,
                    "History batch insert failed, retrying: {e}"
                );
                tokio::time::sleep(backoff).await;
                backoff *= 2;
            }
            Err(e) => {
                metrics::counter!("pulsoid_batch_flush_errors_total").increment(1);
                metrics::counter!("pulsoid_batch_rows_discarded_total").increment(buf.len() as u64);
                tracing::error!(
                    rows = buf.len(),
                    attempts = attempt + 1,
                    "History batch insert failed; discarding batch: {e}"
                );
                break;
            }
        }
    }
    buf.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn row(user: &str, t: i64) -> HistoryRow {
        HistoryRow {
            user_id: user.into(),
            bpm: 60,
            recorded_at: t,
            received_at_us: t * 1_000_000,
        }
    }

    /// Records every batch it is asked to insert; fails the first `fail`
    /// attempts.
    #[derive(Clone, Default)]
    struct FakeSink {
        batches: Arc<Mutex<Vec<Vec<HistoryRow>>>>,
        attempts: Arc<Mutex<u32>>,
        fail: u32,
    }

    impl FakeSink {
        fn failing(fail: u32) -> Self {
            Self {
                fail,
                ..Default::default()
            }
        }
        fn batches(&self) -> Vec<Vec<HistoryRow>> {
            self.batches.lock().unwrap().clone()
        }
        fn attempts(&self) -> u32 {
            *self.attempts.lock().unwrap()
        }
    }

    impl RowSink for FakeSink {
        async fn insert(&mut self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
            let n = {
                let mut a = self.attempts.lock().unwrap();
                *a += 1;
                *a
            };
            if n <= self.fail {
                return Err(sqlx::Error::PoolTimedOut);
            }
            self.batches.lock().unwrap().push(rows.to_vec());
            Ok(rows.len() as u64)
        }
    }

    fn config() -> BatchConfig {
        BatchConfig {
            capacity: 16,
            max_rows: 3,
            max_delay: Duration::from_secs(5),
            retries: 2,
            retry_backoff: Duration::from_millis(200),
        }
    }

    /// Let the writer task run until it is idle again.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn flushes_when_the_batch_is_full() {
        let sink = FakeSink::default();
        let (writer, tx) = BatchWriter::spawn(sink.clone(), config());
        for t in 0..3 {
            assert!(tx.enqueue(row("a", t)));
        }
        settle().await;
        assert_eq!(sink.batches().len(), 1);
        assert_eq!(sink.batches()[0].len(), 3);
        writer.flush_and_join().await;
    }

    #[tokio::test(start_paused = true)]
    async fn flushes_a_partial_batch_after_max_delay() {
        let sink = FakeSink::default();
        let (writer, tx) = BatchWriter::spawn(sink.clone(), config());
        tx.enqueue(row("a", 1));
        tx.enqueue(row("b", 1));
        settle().await;
        assert!(sink.batches().is_empty());

        tokio::time::sleep(Duration::from_millis(4_900)).await;
        settle().await;
        assert!(sink.batches().is_empty(), "flushed before max_delay");

        tokio::time::sleep(Duration::from_millis(200)).await;
        settle().await;
        assert_eq!(sink.batches(), vec![vec![row("a", 1), row("b", 1)]]);
        writer.flush_and_join().await;
    }

    #[tokio::test(start_paused = true)]
    async fn delay_is_measured_from_the_oldest_buffered_row() {
        let sink = FakeSink::default();
        let (writer, tx) = BatchWriter::spawn(sink.clone(), config());
        tx.enqueue(row("a", 1));
        settle().await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        // A later row must not push the deadline back.
        tx.enqueue(row("a", 2));
        settle().await;
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        settle().await;
        assert_eq!(sink.batches().len(), 1);
        writer.flush_and_join().await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_flushes_everything_still_queued() {
        let sink = FakeSink::default();
        let (writer, tx) = BatchWriter::spawn(sink.clone(), config());
        // 7 rows: two full batches during the drain plus a tail of one.
        for t in 0..7 {
            tx.enqueue(row("a", t));
        }
        writer.flush_and_join().await;
        let total: usize = sink.batches().iter().map(Vec::len).sum();
        assert_eq!(total, 7);
        assert!(sink.batches().iter().all(|b| b.len() <= 3));
        // The writer is gone; later rows are refused, not silently lost.
        assert!(!tx.enqueue(row("a", 99)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_drops_instead_of_blocking() {
        let sink = FakeSink::default();
        let cfg = BatchConfig {
            capacity: 2,
            ..config()
        };
        let (writer, tx) = BatchWriter::spawn(sink.clone(), cfg);
        // The writer has not run yet, so the channel's 2 slots fill up.
        assert!(tx.enqueue(row("a", 1)));
        assert!(tx.enqueue(row("a", 2)));
        assert!(!tx.enqueue(row("a", 3)));
        assert!(tx.dropping.load(Ordering::Relaxed));
        writer.flush_and_join().await;
        assert!(
            !tx.dropping.load(Ordering::Relaxed),
            "a successful flush re-arms the warning"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transient_errors_are_retried() {
        let sink = FakeSink::failing(2);
        let (writer, tx) = BatchWriter::spawn(sink.clone(), config());
        for t in 0..3 {
            tx.enqueue(row("a", t));
        }
        writer.flush_and_join().await;
        assert_eq!(sink.attempts(), 3);
        assert_eq!(sink.batches().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_that_keeps_failing_is_discarded() {
        let sink = FakeSink::failing(3);
        let (writer, tx) = BatchWriter::spawn(sink.clone(), config());
        for t in 0..3 {
            tx.enqueue(row("a", t));
        }
        settle().await;
        // 1 attempt + 2 retries (200 ms, 400 ms), then given up.
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(sink.attempts(), 3);
        assert!(sink.batches().is_empty());

        // The writer is still alive and the buffer was cleared.
        tx.enqueue(row("b", 1));
        writer.flush_and_join().await;
        assert_eq!(sink.batches(), vec![vec![row("b", 1)]]);
    }
}
