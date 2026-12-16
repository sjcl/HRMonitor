//! Supervision, configuration safety and long-running batches, against a
//! real NATS JetStream and TimescaleDB (see `support/mod.rs`).

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use common::history::{
    HistoryBatch, HistoryRow, consumer_config, dlq_config, ensure_stream, stream_config,
};
use history_writer::consumer::WriterConfig;
use history_writer::store::{PgStore, RowStore};
use pulsoid_ingest::history_publisher::{GateState, StreamGate};
use support::{Env, US, row, setup, wait_until};
use tokio_util::sync::CancellationToken;

fn fast_writer() -> WriterConfig {
    WriterConfig {
        fetch_expires: Duration::from_millis(200),
        backoff_initial: Duration::from_millis(100),
        backoff_max: Duration::from_millis(400),
        misconfigured_retry: Duration::from_millis(300),
        config_recheck: Duration::from_millis(300),
        ..WriterConfig::default()
    }
}

fn spawn_writer<S: RowStore>(
    env: &Env,
    store: S,
    config: WriterConfig,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let stop = CancellationToken::new();
    let task = tokio::spawn(history_writer::run_with(
        env.js.clone(),
        env.names.clone(),
        store,
        env.settings.clone(),
        config,
        stop.clone(),
    ));
    (stop, task)
}

async fn stop(handle: (CancellationToken, tokio::task::JoinHandle<()>)) {
    handle.0.cancel();
    handle.1.await.unwrap();
}

async fn publish(env: &Env, rows: Vec<HistoryRow>) {
    let batch = HistoryBatch::new(rows);
    env.js
        .send_publish(
            env.names.subject.clone(),
            async_nats::jetstream::message::PublishMessage::build()
                .payload(Bytes::from(batch.encode()))
                .message_id(batch.batch_id.to_string()),
        )
        .await
        .unwrap()
        .await
        .unwrap();
}

/// Panics on the first `panics` inserts: a bug in the consumer task.
#[derive(Clone)]
struct PanicStore {
    inner: PgStore,
    panics: Arc<AtomicI64>,
}

impl RowStore for PanicStore {
    async fn insert(&self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
        if self.panics.fetch_sub(1, Ordering::SeqCst) > 0 {
            panic!("injected history writer panic");
        }
        self.inner.insert(rows).await
    }
    async fn refresh_aggregate(&self, from: i64, to: i64) -> Result<(), sqlx::Error> {
        self.inner.refresh_aggregate(from, to).await
    }
    async fn ping(&self) -> Result<(), sqlx::Error> {
        self.inner.ping().await
    }
}

/// A crashed consumer task must not leave the role "running" while nothing is
/// consumed: it is restarted, and the message it held is re-delivered.
#[tokio::test]
async fn a_panicking_consumer_is_restarted_and_nothing_is_lost() {
    let Some(env) = setup().await else { return };
    let user = env.create_user().await;
    let t = env.db_now().await - 600;
    let store = PanicStore {
        inner: PgStore(env.db.clone()),
        panics: Arc::new(AtomicI64::new(1)),
    };
    let writer = spawn_writer(&env, store, fast_writer());
    // Wait for setup, then publish.
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.js.get_stream(&env.names.stream).await.is_ok()
        })
        .await
    );
    publish(
        &env,
        (0..50)
            .map(|i| row(&user, t + i, 70, (t + i) * US))
            .collect(),
    )
    .await;

    // One panic → restart after ~1 s; AckWait (30 s) then brings the message
    // the dead task held back to the restarted consumer.
    assert!(
        wait_until(Duration::from_secs(45), || async {
            env.count_of(std::slice::from_ref(&user)).await == 50
        })
        .await,
        "stored {}",
        env.count_of(std::slice::from_ref(&user)).await
    );
    stop(writer).await;
    env.cleanup(vec![user]).await;
}

/// An existing stream with `DiscardOld` would evict unwritten history. The
/// writer must not consume from it (it is never deleted or re-created), and
/// must resume on its own once an operator fixes it.
#[tokio::test]
async fn an_unsafe_stream_is_not_used_until_it_is_fixed() {
    let Some(env) = setup().await else { return };
    let user = env.create_user().await;
    let t = env.db_now().await - 600;
    let good = stream_config(&env.names, &env.settings);
    let mut unsafe_cfg = good.clone();
    unsafe_cfg.discard = async_nats::jetstream::stream::DiscardPolicy::Old;
    env.js.create_stream(unsafe_cfg).await.unwrap();
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    publish(
        &env,
        (0..20)
            .map(|i| row(&user, t + i, 70, (t + i) * US))
            .collect(),
    )
    .await;

    let writer = spawn_writer(&env, PgStore(env.db.clone()), fast_writer());
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(env.count_of(std::slice::from_ref(&user)).await, 0);
    assert_eq!(
        env.stream_messages(&env.names.stream).await,
        1,
        "kept, not deleted"
    );
    assert!(
        env.js
            .get_stream(&env.names.stream)
            .await
            .unwrap()
            .get_consumer::<async_nats::jetstream::consumer::pull::Config>(&env.names.consumer)
            .await
            .is_err(),
        "no consumer is created on an unsafe stream"
    );

    // The operator fixes the stream: consumption starts by itself.
    env.js.update_stream(good).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.count_of(std::slice::from_ref(&user)).await == 20
        })
        .await
    );
    stop(writer).await;
    env.cleanup(vec![user]).await;
}

/// The stream turns unsafe while the writer runs: consumption stops (nothing
/// is lost, messages stay in the stream) and resumes when it is fixed.
#[tokio::test]
async fn a_stream_made_unsafe_at_runtime_stops_consumption_until_fixed() {
    let Some(env) = setup().await else { return };
    let user = env.create_user().await;
    let t = env.db_now().await - 600;
    let writer = spawn_writer(&env, PgStore(env.db.clone()), fast_writer());
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.js.get_stream(&env.names.stream).await.is_ok()
        })
        .await
    );
    publish(&env, vec![row(&user, t, 70, t * US)]).await;
    assert!(
        wait_until(Duration::from_secs(5), || async {
            env.count_of(std::slice::from_ref(&user)).await == 1
        })
        .await
    );

    let good = stream_config(&env.names, &env.settings);
    let mut unsafe_cfg = good.clone();
    unsafe_cfg.discard = async_nats::jetstream::stream::DiscardPolicy::Old;
    env.js.update_stream(unsafe_cfg).await.unwrap();
    // Let a re-check (300 ms) notice it.
    tokio::time::sleep(Duration::from_secs(2)).await;
    publish(&env, vec![row(&user, t + 1, 71, (t + 1) * US)]).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(env.count_of(std::slice::from_ref(&user)).await, 1);
    assert_eq!(env.stream_messages(&env.names.stream).await, 1);

    env.js.update_stream(good).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.count_of(std::slice::from_ref(&user)).await == 2
        })
        .await
    );
    stop(writer).await;
    env.cleanup(vec![user]).await;
}

/// A consumer that gives up after N deliveries would drop history: not used.
#[tokio::test]
async fn a_consumer_with_finite_max_deliver_is_not_used_until_fixed() {
    let Some(env) = setup().await else { return };
    let user = env.create_user().await;
    let t = env.db_now().await - 600;
    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    let stream = env.js.get_stream(&env.names.stream).await.unwrap();
    let mut bad = consumer_config(&env.names);
    bad.max_deliver = 3;
    stream.create_consumer(bad).await.unwrap();
    publish(&env, vec![row(&user, t, 70, t * US)]).await;

    let writer = spawn_writer(&env, PgStore(env.db.clone()), fast_writer());
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(env.count_of(std::slice::from_ref(&user)).await, 0);

    stream
        .update_consumer(consumer_config(&env.names))
        .await
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.count_of(std::slice::from_ref(&user)).await == 1
        })
        .await
    );
    stop(writer).await;
    env.cleanup(vec![user]).await;
}

/// ingest side: the guard closes the publisher's gate for an unsafe stream and
/// re-opens it once fixed; a safe stream opens it.
#[tokio::test]
async fn the_ingest_guard_gates_publishing_on_the_stream_configuration() {
    let Some(env) = setup().await else { return };
    let good = stream_config(&env.names, &env.settings);
    let mut unsafe_cfg = good.clone();
    unsafe_cfg.storage = async_nats::jetstream::stream::StorageType::Memory;
    env.js.create_stream(unsafe_cfg).await.unwrap();

    let gate = StreamGate::pending();
    let guard = tokio::spawn(pulsoid_ingest::guard_history_stream(
        env.js.clone(),
        env.names.clone(),
        env.settings.clone(),
        gate.clone(),
        Duration::from_millis(300),
    ));
    assert!(
        wait_until(Duration::from_secs(5), || async {
            gate.state() == GateState::Unsafe
        })
        .await
    );
    // Storage cannot be edited: the operator replaces the (empty) stream.
    env.js.delete_stream(&env.names.stream).await.unwrap();
    env.js.create_stream(good).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || async {
            gate.state() == GateState::Open
        })
        .await
    );
    guard.abort();
    env.cleanup(vec![]).await;
}

/// Sleeps in every insert and counts them.
#[derive(Clone)]
struct SlowStore {
    inner: PgStore,
    delay: Duration,
    inserts: Arc<AtomicI64>,
}

impl RowStore for SlowStore {
    async fn insert(&self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
        self.inserts.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.inner.insert(rows).await
    }
    async fn refresh_aggregate(&self, from: i64, to: i64) -> Result<(), sqlx::Error> {
        self.inner.refresh_aggregate(from, to).await
    }
    async fn ping(&self) -> Result<(), sqlx::Error> {
        self.inner.ping().await
    }
}

/// One fetched batch takes much longer than AckWait in total (three slow
/// statements). Progress acks cover every not-yet-settled message of the
/// batch, including those waiting for their turn, so none is re-delivered
/// (which would show up as extra inserts).
#[tokio::test]
async fn messages_waiting_in_a_slow_batch_are_kept_in_progress() {
    let Some(env) = setup().await else { return };
    let user = env.create_user().await;
    let t = env.db_now().await - 600;
    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    // A short AckWait (a "limits only" difference: used as it is).
    let mut c = consumer_config(&env.names);
    c.ack_wait = Duration::from_secs(2);
    env.js
        .get_stream(&env.names.stream)
        .await
        .unwrap()
        .create_consumer(c)
        .await
        .unwrap();
    for m in 0..3i64 {
        publish(
            &env,
            (0..100)
                .map(|i| {
                    let s = t + m * 100 + i;
                    row(&user, s, 70, s * US)
                })
                .collect(),
        )
        .await;
    }

    let inserts = Arc::new(AtomicI64::new(0));
    let store = SlowStore {
        inner: PgStore(env.db.clone()),
        delay: Duration::from_millis(2500),
        inserts: inserts.clone(),
    };
    let writer = spawn_writer(
        &env,
        store,
        WriterConfig {
            // One message per statement: 3 × 2.5 s in one fetched batch.
            max_rows: 100,
            progress_interval: Duration::from_millis(500),
            ..fast_writer()
        },
    );
    assert!(
        wait_until(Duration::from_secs(20), || async {
            env.count_of(std::slice::from_ref(&user)).await == 300
        })
        .await
    );
    // Give any re-delivery time to show up.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        inserts.load(Ordering::SeqCst),
        3,
        "no message was re-delivered"
    );
    assert_eq!(env.stream_messages(&env.names.stream).await, 0);
    stop(writer).await;
    env.cleanup(vec![user]).await;
}

/// Hangs in the first insert until cancelled, then behaves.
#[derive(Clone)]
struct HangingStore {
    inner: PgStore,
    hung: Arc<AtomicBool>,
    /// The hanging insert's future was dropped (its task aborted).
    cancelled: Arc<AtomicBool>,
    /// Inserts running right now.
    active: Arc<AtomicI64>,
    /// Most inserts ever seen running at the same time.
    max_active: Arc<AtomicI64>,
}

struct OnDrop<F: FnMut()>(F);
impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}

impl RowStore for HangingStore {
    async fn insert(&self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
        let _active = OnDrop(|| {
            self.active.fetch_sub(1, Ordering::SeqCst);
        });
        if !self.hung.swap(true, Ordering::SeqCst) {
            let _cancelled = OnDrop(|| self.cancelled.store(true, Ordering::SeqCst));
            std::future::pending::<()>().await;
        }
        self.inner.insert(rows).await
    }
    async fn refresh_aggregate(&self, from: i64, to: i64) -> Result<(), sqlx::Error> {
        self.inner.refresh_aggregate(from, to).await
    }
    async fn ping(&self) -> Result<(), sqlx::Error> {
        self.inner.ping().await
    }
}

/// The stream turns unsafe while a statement hangs: after `drain_timeout`
/// the old consumer task is aborted (not detached), so once the stream is
/// fixed the new consumer never runs alongside it, and the un-acked message
/// is re-delivered and written exactly once.
#[tokio::test]
async fn a_consumer_that_does_not_drain_is_aborted_before_a_new_one_starts() {
    let Some(env) = setup().await else { return };
    let user = env.create_user().await;
    let t = env.db_now().await - 600;
    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    // Short AckWait so the aborted batch is re-delivered quickly.
    let mut c = consumer_config(&env.names);
    c.ack_wait = Duration::from_secs(2);
    env.js
        .get_stream(&env.names.stream)
        .await
        .unwrap()
        .create_consumer(c)
        .await
        .unwrap();

    let store = HangingStore {
        inner: PgStore(env.db.clone()),
        hung: Arc::new(AtomicBool::new(false)),
        cancelled: Arc::new(AtomicBool::new(false)),
        active: Arc::new(AtomicI64::new(0)),
        max_active: Arc::new(AtomicI64::new(0)),
    };
    let writer = spawn_writer(
        &env,
        store.clone(),
        WriterConfig {
            drain_timeout: Duration::from_millis(500),
            progress_interval: Duration::from_millis(500),
            ..fast_writer()
        },
    );
    publish(&env, vec![row(&user, t, 70, t * US)]).await;
    assert!(
        wait_until(Duration::from_secs(10), || async {
            store.active.load(Ordering::SeqCst) == 1
        })
        .await,
        "the first insert hangs"
    );

    let good = stream_config(&env.names, &env.settings);
    let mut unsafe_cfg = good.clone();
    unsafe_cfg.discard = async_nats::jetstream::stream::DiscardPolicy::Old;
    env.js.update_stream(unsafe_cfg).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || async {
            store.cancelled.load(Ordering::SeqCst)
        })
        .await,
        "the consumer that did not drain was aborted"
    );
    assert_eq!(store.active.load(Ordering::SeqCst), 0);

    env.js.update_stream(good).await.unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || async {
            env.count_of(std::slice::from_ref(&user)).await == 1
        })
        .await,
        "the message is re-delivered to the new consumer"
    );
    assert_eq!(
        store.max_active.load(Ordering::SeqCst),
        1,
        "the old and the new consumer never ran at the same time"
    );
    assert!(
        wait_until(Duration::from_secs(5), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    stop(writer).await;
    env.cleanup(vec![user]).await;
}
