//! The history path must never slow the live path down, and must not lose
//! rows just because JetStream is not ready yet.
//!
//! Real NATS + TimescaleDB; see `support/mod.rs`.

mod support;

use std::time::{Duration, Instant};

use common::history::{
    connect_dedicated, dlq_config, ensure_consumer, ensure_stream, stream_config,
};
use futures_util::StreamExt;
use history_writer::consumer::WriterConfig;
use history_writer::store::PgStore;
use pulsoid_ingest::history_publisher::{HistoryPublisher, JetStreamSink, PublisherConfig};
use support::{US, row, setup, wait_until};
use tokio_util::sync::CancellationToken;

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i]
}

/// Publish `n` live messages on `live` every 5 ms and measure how long each
/// takes to come back through a subscription on the same server.
async fn live_round_trips(live: &async_nats::Client, subject: &str, n: usize) -> Vec<Duration> {
    let mut sub = live.subscribe(subject.to_owned()).await.unwrap();
    live.flush().await.unwrap();
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let sent = Instant::now();
        live.publish(subject.to_owned(), "72".into()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), sub.next())
            .await
            .expect("live message did not arrive")
            .unwrap();
        out.push(sent.elapsed());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    out.sort();
    out
}

/// History is pointed at a NATS server that does not exist (JetStream down for
/// good) while the publisher is flooded far beyond its capacity. `enqueue`
/// must stay non-blocking (rows beyond capacity are dropped and counted), and
/// live messages on the live connection must not be delayed by it.
#[tokio::test]
async fn live_messages_are_not_delayed_while_history_cannot_be_published() {
    let Some(env) = setup().await else { return };
    let nats_url = std::env::var("NATS_URL").unwrap();

    // Baseline, history idle.
    let live = async_nats::connect(&nats_url).await.unwrap();
    let subject = format!("{}.live", env.names.subject);
    let baseline = live_round_trips(&live, &subject, 200).await;

    // Port 1: connection refused. `connect_dedicated` returns at once and
    // keeps retrying in the background, as in production at startup.
    let dead = connect_dedicated("nats://127.0.0.1:1", "test-history-unreachable").await;
    let (publisher, tx) = HistoryPublisher::spawn(
        JetStreamSink {
            js: async_nats::jetstream::new(dead),
            subject: env.names.subject.clone(),
            ack_timeout: Duration::from_millis(500),
        },
        PublisherConfig {
            shutdown_timeout: Duration::from_millis(300),
            ..PublisherConfig::default()
        },
    );

    // Flood: 20 000 rows (≈ 200 users × 100 s) as fast as possible, in
    // parallel with the live measurement.
    let flood = tokio::spawn(async move {
        let mut slowest = Duration::ZERO;
        let mut accepted = 0u32;
        for i in 0..20_000i64 {
            let t = Instant::now();
            if tx.enqueue(row(&format!("u{}", i % 200), 1_800_000_000 + i, 70, i * US)) {
                accepted += 1;
            }
            slowest = slowest.max(t.elapsed());
            if i % 500 == 0 {
                tokio::task::yield_now().await;
            }
        }
        (slowest, accepted, tx)
    });
    let during = live_round_trips(&live, &subject, 200).await;
    let (slowest_enqueue, accepted, tx) = flood.await.unwrap();

    eprintln!(
        "live RTT baseline p50={:?} p99={:?} max={:?}; during history outage p50={:?} p99={:?} max={:?}; \
         slowest enqueue={slowest_enqueue:?}; accepted {accepted}/20000",
        percentile(&baseline, 0.5),
        percentile(&baseline, 0.99),
        baseline.last().unwrap(),
        percentile(&during, 0.5),
        percentile(&during, 0.99),
        during.last().unwrap(),
    );
    assert!(
        slowest_enqueue < Duration::from_millis(20),
        "enqueue blocked for {slowest_enqueue:?}"
    );
    // Capacity 4096 in the channel + at most 100 being sealed + 8 × 100
    // awaiting acks: everything else is dropped (and counted), not buffered.
    assert!(accepted <= 4096 + 100 + 800, "accepted {accepted}");
    assert!(accepted >= 4096, "accepted {accepted}");
    assert!(
        percentile(&during, 0.99) < Duration::from_millis(50),
        "live p99 {:?}",
        percentile(&during, 0.99)
    );

    drop(tx);
    let closing = Instant::now();
    publisher.close().await;
    assert!(
        closing.elapsed() < Duration::from_secs(3),
        "close must give up after its timeout, took {:?}",
        closing.elapsed()
    );
    env.cleanup(vec![]).await;
}

/// ingest starts before the stream exists (NATS up, setup not done yet, or
/// JetStream still recovering). Rows published meanwhile are retried, not
/// dropped, and stored once the stream and writer appear.
#[tokio::test]
async fn rows_published_before_the_stream_exists_are_stored_once_it_does() {
    let Some(env) = setup().await else { return };
    let user = env.create_user().await;
    let t = env.db_now().await - 300;

    let (publisher, tx) = HistoryPublisher::spawn(
        JetStreamSink {
            js: env.js.clone(),
            subject: env.names.subject.clone(),
            ack_timeout: Duration::from_millis(500),
        },
        PublisherConfig {
            retry_initial: Duration::from_millis(100),
            retry_max: Duration::from_millis(500),
            ..PublisherConfig::default()
        },
    );
    for i in 0..150 {
        assert!(tx.enqueue(row(&user, t + i, 80, (t + i) * US)));
    }
    // Several failed attempts (no stream → no responders).
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(env.count_of(std::slice::from_ref(&user)).await, 0);

    ensure_stream(&env.js, &stream_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_stream(&env.js, &dlq_config(&env.names, &env.settings))
        .await
        .unwrap();
    ensure_consumer(&env.js, &env.names).await.unwrap();
    let stop = CancellationToken::new();
    let writer = tokio::spawn(history_writer::run_with(
        env.js.clone(),
        env.names.clone(),
        PgStore(env.db.clone()),
        env.settings.clone(),
        WriterConfig {
            fetch_expires: Duration::from_millis(200),
            ..WriterConfig::default()
        },
        stop.clone(),
    ));

    assert!(
        wait_until(Duration::from_secs(10), || async {
            env.count_of(std::slice::from_ref(&user)).await == 150
        })
        .await,
        "stored {}",
        env.count_of(std::slice::from_ref(&user)).await
    );

    publisher.close().await;
    stop.cancel();
    writer.await.unwrap();
    env.cleanup(vec![user]).await;
}
