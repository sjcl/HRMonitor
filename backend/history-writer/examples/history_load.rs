//! Load generator for the history path, used for the fault and performance
//! runs in docs/history-jetstream-validation.md. Not part of the binary.
//!
//! It plays the part of pulsoid-ingest: `LOAD_USERS` users at 1 Hz each go
//! through the real `HistoryPublisher` (its own NATS connection) into the
//! production `HR_HISTORY` stream, while a separate "live" connection measures
//! Core NATS round trips the way `hr.received` would see them. Run the real
//! `hrmonitor history-writer` next to it, inject faults, and at the end it
//! waits until the database holds every row it got a publish ACK for.
//!
//! ```bash
//! DATABASE_URL=... NATS_URL=... LOAD_USERS=100 LOAD_SECONDS=120 \
//!   cargo run --release -p history-writer --example history_load
//! ```
//!
//! Every row has a unique `(user_id, recorded_at)`, so "stored rows" equals
//! "accepted rows" exactly when nothing was lost. The users are named
//! `load-<run>-<n>` and deleted afterwards unless `LOAD_KEEP=1`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::history::{
    HistoryNames, StreamSettings, connect_dedicated, dlq_config, ensure_consumer, ensure_stream,
    stream_config,
};
use common::ingest::HistoryRow;
use common::time::{ReceiveClock, unix_now_secs};
use futures_util::StreamExt;
use pulsoid_ingest::history_publisher::{HistoryPublisher, JetStreamSink, PublisherConfig};

fn var(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn pct(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    sorted[((sorted.len() as f64 - 1.0) * p).round() as usize]
}

#[tokio::main]
async fn main() {
    let db_url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let nats_url = std::env::var("NATS_URL").expect("NATS_URL");
    let users_n = var("LOAD_USERS", 100) as usize;
    let seconds = var("LOAD_SECONDS", 60);
    let drain_secs = var("LOAD_DRAIN_SECS", 300);
    let keep = std::env::var("LOAD_KEEP").is_ok_and(|v| v == "1");

    let db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&db_url)
        .await
        .expect("database");
    let run = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let mut users = Vec::with_capacity(users_n);
    for i in 0..users_n {
        let id = format!("load-{run}-{i}");
        sqlx::query("INSERT INTO users (id, display_name) VALUES ($1, 'history load')")
            .bind(&id)
            .execute(&db)
            .await
            .unwrap();
        users.push(id);
    }

    // As pulsoid-ingest: a live connection and a dedicated history one.
    let live = async_nats::ConnectOptions::new()
        .name("history-load-live")
        .retry_on_initial_connect()
        .connect(&nats_url)
        .await
        .unwrap();
    let history = connect_dedicated(&nats_url, "history-load-history").await;
    let js = async_nats::jetstream::new(history);
    let names = HistoryNames::production();
    let settings = StreamSettings::from_env();
    for cfg in [
        stream_config(&names, &settings),
        dlq_config(&names, &settings),
    ] {
        ensure_stream(&js, &cfg).await.expect("stream");
    }
    ensure_consumer(&js, &names).await.expect("consumer");

    let (publisher, tx) = HistoryPublisher::spawn(
        JetStreamSink::new(js, names.subject.clone(), Duration::from_secs(2)),
        PublisherConfig::default(),
    );

    // Live probe: one Core NATS round trip every 100 ms.
    let live_subject = format!("hr.received.load-{run}");
    let rtts = Arc::new(std::sync::Mutex::new(Vec::<Duration>::new()));
    let live_lost = Arc::new(AtomicU64::new(0));
    let probe = {
        let live = live.clone();
        let rtts = rtts.clone();
        let live_lost = live_lost.clone();
        tokio::spawn(async move {
            let mut sub = live.subscribe(live_subject.clone()).await.unwrap();
            // Each probe carries its sequence number: after a reconnect, probes
            // buffered during the outage arrive late and must not be matched
            // to the current one. Runs until the task is aborted.
            let mut seq: u64 = 0;
            loop {
                seq += 1;
                let sent = Instant::now();
                if live
                    .publish(live_subject.clone(), seq.to_string().into())
                    .await
                    .is_err()
                {
                    live_lost.fetch_add(1, Ordering::Relaxed);
                } else {
                    let want = seq.to_string();
                    let got = tokio::time::timeout(Duration::from_millis(500), async {
                        while let Some(m) = sub.next().await {
                            if m.payload == want.as_bytes() {
                                return true;
                            }
                        }
                        false
                    })
                    .await;
                    match got {
                        Ok(true) => rtts.lock().unwrap().push(sent.elapsed()),
                        _ => {
                            live_lost.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    };

    println!("run={run} users={users_n} seconds={seconds}");
    let start_secs = unix_now_secs() - seconds as i64 - 60;
    let mut clocks: Vec<ReceiveClock> = (0..users_n).map(|_| ReceiveClock::new()).collect();
    let (mut accepted, mut dropped) = (0u64, 0u64);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let began = Instant::now();
    for s in 0..seconds {
        tick.tick().await;
        // Spread each second's rows over the second, like independent workers.
        let per_slice = users_n.div_ceil(10);
        for (slice, chunk) in users.chunks(per_slice).enumerate() {
            for (j, user) in chunk.iter().enumerate() {
                let i = slice * per_slice + j;
                let ok = tx.enqueue(HistoryRow {
                    user_id: user.clone(),
                    recorded_at: start_secs + s as i64,
                    received_at_us: clocks[i].tick(),
                    bpm: 60 + ((s as usize + i) % 90) as i32,
                });
                if ok { accepted += 1 } else { dropped += 1 }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if (s + 1) % 10 == 0 {
            let mut r = rtts.lock().unwrap();
            r.sort();
            println!(
                "t={:>4}s accepted={accepted} dropped={dropped} live_rtt p50={:?} p99={:?} max={:?} live_lost={}",
                began.elapsed().as_secs(),
                pct(&r, 0.5),
                pct(&r, 0.99),
                r.last().copied().unwrap_or_default(),
                live_lost.load(Ordering::Relaxed),
            );
            r.clear();
        }
    }
    drop(tx);
    let closing = Instant::now();
    publisher.close().await;
    probe.abort();
    println!(
        "publisher closed in {:?}; accepted={accepted} dropped_at_enqueue={dropped}",
        closing.elapsed()
    );

    let deadline = Instant::now() + Duration::from_secs(drain_secs);
    let mut stored: i64;
    loop {
        stored =
            sqlx::query_scalar("SELECT count(*) FROM heart_rate_records WHERE user_id = ANY($1)")
                .bind(&users)
                .fetch_one(&db)
                .await
                .unwrap_or(-1);
        if stored >= accepted as i64 || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    println!(
        "RESULT accepted={accepted} stored={stored} missing={} drained_after={:?}",
        accepted as i64 - stored,
        closing.elapsed()
    );

    if !keep {
        sqlx::query("DELETE FROM heart_rate_records WHERE user_id = ANY($1)")
            .bind(&users)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM users WHERE id = ANY($1)")
            .bind(&users)
            .execute(&db)
            .await
            .unwrap();
    }
}
