//! History path against a real NATS JetStream and TimescaleDB.
//!
//! See `support/mod.rs` for the environment these need.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use common::history::{
    HistoryBatch, HistoryRow, StreamStatus, consumer_config, dlq_config, ensure_consumer,
    ensure_stream, stream_config,
};
use history_writer::consumer::{Writer, WriterConfig};
use history_writer::store::{PgStore, RowStore};
use pulsoid_ingest::history_publisher::{
    HistoryPublisher, HistorySink, JetStreamSink, PublishFailure, PublisherConfig,
};
use support::{Env, US, row, setup, wait_until};
use tokio_util::sync::CancellationToken;

fn fast_writer() -> WriterConfig {
    WriterConfig {
        fetch_expires: Duration::from_millis(200),
        backoff_initial: Duration::from_millis(100),
        backoff_max: Duration::from_millis(400),
        ..WriterConfig::default()
    }
}

/// Run the full writer role (setup + consume) on `env`'s names until the
/// returned token is cancelled.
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

fn sink(env: &Env) -> JetStreamSink {
    JetStreamSink::new(
        env.js.clone(),
        env.names.subject.clone(),
        Duration::from_secs(2),
    )
}

async fn publish_batch(env: &Env, batch: &HistoryBatch) {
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

async fn ensure_all(env: &Env) {
    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_consumer(&env.js, &env.names).await.unwrap();
}

#[tokio::test]
async fn setup_is_idempotent_concurrent_and_never_rewrites_a_stream() {
    let Some(env) = setup().await else { return };
    let config = stream_config(&env.names, &env.settings);

    // Eight processes starting at once: exactly one creates, all succeed.
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let js = env.js.clone();
        let config = config.clone();
        let names = env.names.clone();
        tasks.push(tokio::spawn(async move {
            let s = ensure_stream(&js, &config).await.unwrap();
            let (_, mismatches) = ensure_consumer(&js, &names).await.unwrap();
            assert!(mismatches.is_empty(), "{mismatches:?}");
            s
        }));
    }
    let mut created = 0;
    for t in tasks {
        match t.await.unwrap() {
            StreamStatus::Created => created += 1,
            StreamStatus::Existing { mismatches } => assert!(mismatches.is_empty()),
        }
    }
    assert!((1..=8).contains(&created));
    let mut stream = env.js.get_stream(&env.names.stream).await.unwrap();
    let info = stream.info().await.unwrap().clone();
    assert_eq!(info.state.consumer_count, 1, "one shared durable consumer");

    // Store a message, then "restart" with different limits: the difference is
    // reported, nothing is changed or deleted.
    let user = "u-setup".to_string();
    publish_batch(
        &env,
        &HistoryBatch::new(vec![row(&user, 1_800_000_000, 70, 1_800_000_000 * US)]),
    )
    .await;
    let mut other = env.settings.clone();
    other.max_bytes *= 2;
    let StreamStatus::Existing { mismatches } =
        ensure_stream(&env.js, &stream_config(&env.names, &other))
            .await
            .unwrap()
    else {
        panic!("must not re-create");
    };
    assert_eq!(mismatches.len(), 1, "{mismatches:?}");
    assert_eq!(mismatches[0].field, "max_bytes");
    assert_eq!(mismatches[0].severity, common::history::Severity::Warn);
    assert_eq!(env.stream_messages(&env.names.stream).await, 1);
    let mut stream = env.js.get_stream(&env.names.stream).await.unwrap();
    assert_eq!(
        stream.info().await.unwrap().config.max_bytes,
        env.settings.max_bytes as i64
    );

    env.cleanup(vec![]).await;
}

#[tokio::test]
async fn publisher_to_writer_end_to_end() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let a = env.create_user().await;
    let b = env.create_user().await;
    let t = env.db_now().await - 600;

    let (publisher, tx) = HistoryPublisher::spawn(sink(&env), PublisherConfig::default());
    // 250 rows at once: two full 100-row messages and one partial.
    for i in 0..250 {
        let user = if i % 2 == 0 { &a } else { &b };
        assert!(tx.enqueue(row(user, t + i / 2, 60 + (i % 50) as i32, (t + i) * US)));
    }
    assert!(
        wait_until(Duration::from_secs(5), || async {
            env.stream_messages(&env.names.stream).await == 3
        })
        .await,
        "100 + 100 + 50 rows → 3 messages"
    );

    let writer = spawn_writer(&env, PgStore(env.db.clone()), fast_writer());
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.count_of(&[a.clone(), b.clone()]).await == 250
        })
        .await
    );
    // Acked messages leave the work queue.
    assert!(
        wait_until(Duration::from_secs(5), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    let mut c = env
        .js
        .get_stream(&env.names.stream)
        .await
        .unwrap()
        .get_consumer::<async_nats::jetstream::consumer::pull::Config>(&env.names.consumer)
        .await
        .unwrap();
    let info = c.info().await.unwrap();
    assert_eq!(info.num_ack_pending, 0);
    assert_eq!(info.num_pending, 0);

    // A trickle: one row is published within ~200 ms and stored soon after.
    let started = std::time::Instant::now();
    tx.enqueue(row(&a, t + 500, 99, (t + 500) * US));
    assert!(
        wait_until(Duration::from_secs(5), || async {
            env.rows_of(&a).await.iter().any(|r| r.0 == t + 500)
        })
        .await
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    publisher.close().await;
    stop(writer).await;
    env.cleanup(vec![a, b]).await;
}

#[tokio::test]
async fn a_small_batch_is_published_after_max_delay() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let (publisher, tx) = HistoryPublisher::spawn(sink(&env), PublisherConfig::default());
    tx.enqueue(row("u-delay", 1_800_000_000, 70, 1_800_000_000 * US));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        env.stream_messages(&env.names.stream).await,
        0,
        "not before 200 ms"
    );
    assert!(
        wait_until(Duration::from_secs(2), || async {
            env.stream_messages(&env.names.stream).await == 1
        })
        .await
    );
    publisher.close().await;
    env.cleanup(vec![]).await;
}

#[tokio::test]
async fn a_republished_batch_id_is_stored_once() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let s = sink(&env);
    let batch = HistoryBatch::new(vec![row("u-dup", 1_800_000_000, 70, 1_800_000_000 * US)]);
    let payload = Bytes::from(batch.encode());
    let first = s
        .publish(batch.batch_id.to_string(), payload.clone())
        .await
        .unwrap();
    // E.g. the ack of the first attempt was lost and the publisher retried.
    let second = s
        .publish(batch.batch_id.to_string(), payload)
        .await
        .unwrap();
    assert!(!first.duplicate);
    assert!(second.duplicate);
    assert_eq!(env.stream_messages(&env.names.stream).await, 1);
    env.cleanup(vec![]).await;
}

#[tokio::test]
async fn a_full_stream_refuses_new_messages_and_keeps_old_ones() {
    let Some(env) = setup().await else { return };
    let mut settings = env.settings.clone();
    settings.max_bytes = 1 << 20; // 1 MiB, the minimum.
    ensure_stream(&env.js, &stream_config(&env.names, &settings))
        .await
        .unwrap();
    let s = sink(&env);
    // ~40 KiB messages until refused.
    let rows: Vec<HistoryRow> = (0..400)
        .map(|i| {
            row(
                "u-full-xxxxxxxxxxxxxxxxxxxxxxxxxxxx",
                1_800_000_000 + i,
                70,
                1_800_000_000 * US + i,
            )
        })
        .collect();
    let mut stored = 0;
    let mut refused = None;
    for _ in 0..100 {
        let b = HistoryBatch::new(rows.clone());
        match s
            .publish(b.batch_id.to_string(), Bytes::from(b.encode()))
            .await
        {
            Ok(_) => stored += 1,
            Err(e) => {
                refused = Some(e);
                break;
            }
        }
    }
    assert_eq!(
        refused,
        Some(PublishFailure::StreamFull),
        "DiscardNew refuses"
    );
    assert!(stored > 10);
    // Nothing already stored was evicted.
    assert_eq!(env.stream_messages(&env.names.stream).await, stored);
    env.cleanup(vec![]).await;
}

/// Fails the first `fail` inserts like an unreachable database would.
#[derive(Clone)]
struct FlakyStore {
    inner: PgStore,
    /// Remaining failures; counts down past zero (signed, so `fetch_sub`
    /// works on every supported toolchain).
    fail: Arc<AtomicI64>,
    pings_fail: Arc<AtomicI64>,
}

impl RowStore for FlakyStore {
    async fn insert(&self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
        if self.fail.fetch_sub(1, Ordering::SeqCst) > 0 {
            return Err(sqlx::Error::PoolTimedOut);
        }
        self.inner.insert(rows).await
    }
    async fn refresh_aggregate(&self, from: i64, to: i64) -> Result<(), sqlx::Error> {
        self.inner.refresh_aggregate(from, to).await
    }
    async fn ping(&self) -> Result<(), sqlx::Error> {
        if self.pings_fail.fetch_sub(1, Ordering::SeqCst) > 0 {
            return Err(sqlx::Error::PoolTimedOut);
        }
        self.inner.ping().await
    }
}

#[tokio::test]
async fn database_errors_are_retried_not_discarded() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let u = env.create_user().await;
    let t = env.db_now().await - 600;
    for i in 0..5 {
        publish_batch(
            &env,
            &HistoryBatch::new(vec![row(&u, t + i, 70, (t + i) * US)]),
        )
        .await;
    }
    // Five failed inserts and three failed pings: far more than the old
    // "2 retries, then discard" writer survived.
    let store = FlakyStore {
        inner: PgStore(env.db.clone()),
        fail: Arc::new(AtomicI64::new(5)),
        pings_fail: Arc::new(AtomicI64::new(3)),
    };
    let writer = spawn_writer(&env, store.clone(), fast_writer());
    assert!(
        wait_until(Duration::from_secs(20), || async {
            env.count_of(std::slice::from_ref(&u)).await == 5
        })
        .await
    );
    // Counts down past zero: every injected failure was used.
    assert!(store.fail.load(Ordering::SeqCst) <= 0);
    assert!(
        wait_until(Duration::from_secs(5), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    stop(writer).await;
    env.cleanup(vec![u]).await;
}

#[tokio::test]
async fn commit_without_ack_is_redelivered_and_is_a_no_op() {
    let Some(env) = setup().await else { return };
    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    // Same durable, short AckWait so the test does not wait 30 s. A writer
    // started later reuses it (and reports the difference).
    let mut cfg = consumer_config(&env.names);
    cfg.ack_wait = Duration::from_secs(2);
    let stream = env.js.get_stream(&env.names.stream).await.unwrap();
    let consumer = stream.create_consumer(cfg).await.unwrap();
    let u = env.create_user().await;
    let t = env.db_now().await - 600;
    publish_batch(&env, &HistoryBatch::new(vec![row(&u, t, 70, t * US + 7)])).await;

    // A writer that commits and dies before acking.
    use futures_util::StreamExt;
    let mut msgs = consumer.fetch().max_messages(1).messages().await.unwrap();
    let msg = msgs.next().await.unwrap().unwrap();
    let batch = common::history::decode(&msg.payload).unwrap();
    common::ingest::insert_samples_multi(&env.db, &batch.rows)
        .await
        .unwrap();
    drop(msg);
    let xmin: String =
        sqlx::query_scalar("SELECT xmin::text FROM heart_rate_records WHERE user_id = $1")
            .bind(&u)
            .fetch_one(&env.db)
            .await
            .unwrap();

    // The replacement writer gets it again after AckWait, re-applies it as a
    // no-op, and acks it.
    let writer = spawn_writer(&env, PgStore(env.db.clone()), fast_writer());
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    assert_eq!(env.rows_of(&u).await, vec![(t, 70, t * US + 7)]);
    let xmin2: String =
        sqlx::query_scalar("SELECT xmin::text FROM heart_rate_records WHERE user_id = $1")
            .bind(&u)
            .fetch_one(&env.db)
            .await
            .unwrap();
    assert_eq!(xmin, xmin2, "re-delivery did not UPDATE");
    stop(writer).await;
    env.cleanup(vec![u]).await;
}

#[tokio::test]
async fn unreadable_messages_are_dead_lettered_and_good_data_continues() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let u = env.create_user().await;
    let t = env.db_now().await - 600;
    env.js
        .publish(env.names.subject.clone(), Bytes::from_static(b"{not json"))
        .await
        .unwrap()
        .await
        .unwrap();
    publish_batch(&env, &HistoryBatch::new(vec![row(&u, t, 70, t * US)])).await;

    let writer = spawn_writer(&env, PgStore(env.db.clone()), fast_writer());
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    assert_eq!(env.rows_of(&u).await.len(), 1);
    assert_eq!(env.stream_messages(&env.names.dlq_stream).await, 1);
    let dlq = env.js.get_stream(&env.names.dlq_stream).await.unwrap();
    let letter = dlq.get_raw_message(1).await.unwrap();
    assert_eq!(&letter.payload[..], b"{not json", "raw payload kept");
    assert_eq!(
        letter.headers.get("Hrm-Dlq-Class").unwrap().as_str(),
        "invalid_message"
    );
    assert_eq!(
        letter.headers.get("Hrm-Dlq-Reason").unwrap().as_str(),
        "invalid_json"
    );
    assert_eq!(
        letter.headers.get("Hrm-Dlq-Format").unwrap().as_str(),
        "raw"
    );
    stop(writer).await;
    env.cleanup(vec![u]).await;
}

/// Corrupts rows with `bpm == 199` so the database itself rejects them
/// (a NUL in text is SQLSTATE 22021): exercises isolation of rows that only
/// the database can find invalid.
#[derive(Clone)]
struct PoisonRowStore(PgStore);

impl RowStore for PoisonRowStore {
    async fn insert(&self, rows: &[HistoryRow]) -> Result<u64, sqlx::Error> {
        let rows: Vec<HistoryRow> = rows
            .iter()
            .cloned()
            .map(|mut r| {
                if r.bpm == 199 {
                    r.user_id.push('\0');
                }
                r
            })
            .collect();
        self.0.insert(&rows).await
    }
    async fn refresh_aggregate(&self, from: i64, to: i64) -> Result<(), sqlx::Error> {
        self.0.refresh_aggregate(from, to).await
    }
    async fn ping(&self) -> Result<(), sqlx::Error> {
        self.0.ping().await
    }
}

#[tokio::test]
async fn invalid_rows_are_isolated_and_the_rest_is_stored() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let u = env.create_user().await;
    let t = env.db_now().await - 600;
    let mut rows: Vec<HistoryRow> = (0..40).map(|i| row(&u, t + i, 70, (t + i) * US)).collect();
    rows[3].bpm = 5; // caught by validation
    rows[17].bpm = 199; // rejected by the database (22021)
    rows[31].bpm = 199;
    let batch = HistoryBatch::new(rows);
    publish_batch(&env, &batch).await;

    let writer = spawn_writer(&env, PoisonRowStore(PgStore(env.db.clone())), fast_writer());
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    let stored = env.rows_of(&u).await;
    assert_eq!(stored.len(), 37);
    assert!(
        !stored
            .iter()
            .any(|r| r.0 == t + 3 || r.0 == t + 17 || r.0 == t + 31)
    );
    // One letter for the message, holding exactly the bad rows, re-injectable
    // (same batch id, original received_at_us).
    assert_eq!(env.stream_messages(&env.names.dlq_stream).await, 1);
    let dlq = env.js.get_stream(&env.names.dlq_stream).await.unwrap();
    let letter = dlq.get_raw_message(1).await.unwrap();
    assert_eq!(
        letter.headers.get("Hrm-Dlq-Format").unwrap().as_str(),
        "hr.history.v1"
    );
    assert_eq!(
        letter.headers.get("Hrm-Dlq-Class").unwrap().as_str(),
        "invalid_row"
    );
    let dead = common::history::decode(&letter.payload).unwrap();
    assert_eq!(dead.batch_id, batch.batch_id);
    let mut dead_secs: Vec<i64> = dead.rows.iter().map(|r| r.recorded_at).collect();
    dead_secs.sort();
    assert_eq!(dead_secs, vec![t + 3, t + 17, t + 31]);
    assert!(
        dead.rows
            .iter()
            .all(|r| r.received_at_us == r.recorded_at * US)
    );
    stop(writer).await;
    env.cleanup(vec![u]).await;
}

#[tokio::test]
async fn a_dead_letter_that_cannot_be_stored_keeps_the_original() {
    let Some(env) = setup().await else { return };
    // Main stream and consumer only: no DLQ stream, so dead letters are refused.
    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    let (consumer, _) = ensure_consumer(&env.js, &env.names).await.unwrap();
    env.js
        .publish(env.names.subject.clone(), Bytes::from_static(b"garbage"))
        .await
        .unwrap()
        .await
        .unwrap();
    let stop_token = CancellationToken::new();
    let writer = Writer::new(
        PgStore(env.db.clone()),
        env.js.clone(),
        env.names.clone(),
        fast_writer(),
    );
    let task = tokio::spawn(writer.run(consumer, stop_token.clone()));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        env.stream_messages(&env.names.stream).await,
        1,
        "not acked, not termed"
    );

    // Once the DLQ exists the message moves there.
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    assert_eq!(env.stream_messages(&env.names.dlq_stream).await, 1);
    stop_token.cancel();
    task.await.unwrap();
    env.cleanup(vec![]).await;
}

#[tokio::test]
async fn several_writers_share_the_consumer_and_out_of_order_batches_converge() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let users: Vec<String> =
        futures_util::future::join_all((0..4).map(|_| env.create_user())).await;
    let t = env.db_now().await - 600;
    // A, B, C for the same second, published newest first, in separate
    // messages: whichever writer stores whichever first, C wins.
    let key_user = &users[0];
    for (bpm, rx) in [(80, 30), (85, 20), (80, 10)] {
        publish_batch(
            &env,
            &HistoryBatch::new(vec![row(key_user, t, bpm, t * US + rx)]),
        )
        .await;
    }
    for (i, u) in users.iter().enumerate() {
        for m in 0..10 {
            let rows: Vec<HistoryRow> = (0..50)
                .map(|k| {
                    let s = t + 1 + m * 50 + k;
                    row(u, s, 60 + i as i32, s * US)
                })
                .collect();
            publish_batch(&env, &HistoryBatch::new(rows)).await;
        }
    }
    let w1 = spawn_writer(
        &env,
        PgStore(env.db.clone()),
        WriterConfig {
            fetch_max_messages: 3,
            ..fast_writer()
        },
    );
    let w2 = spawn_writer(
        &env,
        PgStore(env.db.clone()),
        WriterConfig {
            fetch_max_messages: 3,
            ..fast_writer()
        },
    );
    let w3 = spawn_writer(
        &env,
        PgStore(env.db.clone()),
        WriterConfig {
            fetch_max_messages: 3,
            ..fast_writer()
        },
    );
    assert!(
        wait_until(Duration::from_secs(20), || async {
            env.count_of(&users).await == 4 * 500 + 1
        })
        .await
    );
    assert!(
        wait_until(Duration::from_secs(5), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    assert_eq!(env.rows_of(key_user).await[0], (t, 80, t * US + 30));
    // Still one consumer: writers do not create their own.
    let mut stream = env.js.get_stream(&env.names.stream).await.unwrap();
    assert_eq!(stream.info().await.unwrap().state.consumer_count, 1);
    stop(w1).await;
    stop(w2).await;
    stop(w3).await;
    env.cleanup(users).await;
}

#[tokio::test]
async fn rows_older_than_the_refresh_window_are_reaggregated() {
    let Some(env) = setup().await else { return };
    ensure_all(&env).await;
    let u = env.create_user().await;
    // Three days ago: outside the 48 h policy window, inside the
    // uncompressed week. Materialize the range first, so a plain insert would
    // be invisible to heart_rate_1m.
    let base = (env.db_now().await - 3 * 86_400).div_euclid(60) * 60;
    sqlx::query(
        "CALL refresh_continuous_aggregate('heart_rate_1m', to_timestamp($1), to_timestamp($2))",
    )
    .bind(base - 3600)
    .bind(base + 3600)
    .execute(&env.db)
    .await
    .unwrap();
    let rows: Vec<HistoryRow> = (0..120)
        .map(|i| row(&u, base + i, 60 + (i % 7) as i32, (base + i) * US))
        .collect();
    publish_batch(&env, &HistoryBatch::new(rows)).await;
    let writer = spawn_writer(&env, PgStore(env.db.clone()), fast_writer());
    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.stream_messages(&env.names.stream).await == 0
        })
        .await
    );
    // Aggregate and raw agree, minute by minute (materialized data only: the
    // range is far behind the real-time watermark).
    let agg: Vec<(i64, i64, i32, i32)> = sqlx::query_as(
        "SELECT EXTRACT(EPOCH FROM bucket)::BIGINT, sample_count::BIGINT, min_bpm, max_bpm
         FROM heart_rate_1m WHERE user_id = $1 ORDER BY bucket",
    )
    .bind(&u)
    .fetch_all(&env.db)
    .await
    .unwrap();
    let raw: Vec<(i64, i64, i32, i32)> = sqlx::query_as(
        "SELECT EXTRACT(EPOCH FROM time_bucket('1 minute', recorded_at))::BIGINT, count(*)::BIGINT,
                min(bpm), max(bpm)
         FROM heart_rate_records WHERE user_id = $1 GROUP BY 1 ORDER BY 1",
    )
    .bind(&u)
    .fetch_all(&env.db)
    .await
    .unwrap();
    assert_eq!(raw.len(), 2);
    assert_eq!(agg, raw);
    stop(writer).await;
    env.cleanup(vec![u]).await;
}

/// Not an assertion of behaviour: prints the effective on-disk size per row
/// (as JetStream accounts it in `max_bytes`) for capacity planning. Run with
/// `--nocapture`.
#[tokio::test]
async fn measure_stored_bytes_per_row() {
    let Some(env) = setup().await else { return };
    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    let user = "0b9f6e8e-2a7b-4c1f-9d3e-5f6a7b8c9d0e"; // uuid-shaped, like users.id
    let s = sink(&env);
    for rows_per_msg in [100usize, 10, 1] {
        let before = {
            let mut st = env.js.get_stream(&env.names.stream).await.unwrap();
            st.info().await.unwrap().state.bytes
        };
        let msgs = 2000 / rows_per_msg;
        for m in 0..msgs {
            let rows = (0..rows_per_msg)
                .map(|i| {
                    let t = 1_800_000_000 + (m * rows_per_msg + i) as i64;
                    row(user, t, 72, t * US + 123_456)
                })
                .collect();
            let b = HistoryBatch::new(rows);
            s.publish(b.batch_id.to_string(), Bytes::from(b.encode()))
                .await
                .unwrap();
        }
        let after = {
            let mut st = env.js.get_stream(&env.names.stream).await.unwrap();
            st.info().await.unwrap().state.bytes
        };
        println!(
            "rows/message={rows_per_msg}: {:.1} bytes/row, {:.0} bytes/message",
            (after - before) as f64 / (msgs * rows_per_msg) as f64,
            (after - before) as f64 / msgs as f64
        );
    }
    env.cleanup(vec![]).await;
}
