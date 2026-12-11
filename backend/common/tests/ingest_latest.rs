//! `latest_bpm` compare-and-set against a real Redis.
//!
//! The rule that matters — a back-filled (older) sample never rolls the live
//! value backwards — lives in a Lua script, so it can only be tested by Redis
//! executing it. Skipped with a message when `REDIS_URL` is unset; required in
//! CI, like `api-backend/tests/refresh_rotation.rs`.
#![cfg(feature = "ingest")]

use common::ingest::{HeartRateSample, LatestWrite, newest_sample, update_latest};
use common::messages::HeartRateReceived;
use common::redis_keys::{LATEST_BPM_TTL_SECS, latest_bpm_key};
use redis::AsyncCommands;

const NOW: i64 = 1_800_000_000;

async fn connect() -> Option<redis::aio::ConnectionManager> {
    let url = match std::env::var("REDIS_URL") {
        Ok(u) if !u.trim().is_empty() => u,
        _ => {
            assert!(
                std::env::var("CI").is_err(),
                "REDIS_URL must be set in CI: these tests are the only coverage of \
                 the latest_bpm compare-and-set script"
            );
            eprintln!("SKIP: REDIS_URL is not set (e.g. REDIS_URL=redis://127.0.0.1:6379)");
            return None;
        }
    };
    let client = redis::Client::open(url.as_str()).expect("valid REDIS_URL");
    Some(
        redis::aio::ConnectionManager::new_with_config(
            client,
            common::redis_conn::manager_config(),
        )
        .await
        .expect("REDIS_URL is set but unreachable"),
    )
}

fn unique_user() -> String {
    let mut b = [0u8; 12];
    rand::fill(&mut b);
    format!(
        "test-ingest-{}",
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    )
}

fn s(bpm: i32, recorded_at: i64) -> HeartRateSample {
    HeartRateSample { bpm, recorded_at }
}

async fn cached(
    redis: &mut redis::aio::ConnectionManager,
    user: &str,
) -> Option<HeartRateReceived> {
    let raw: Option<String> = redis.get(latest_bpm_key(user)).await.unwrap();
    raw.map(|v| serde_json::from_str(&v).unwrap())
}

async fn cleanup(redis: &mut redis::aio::ConnectionManager, user: &str) {
    let _: () = redis.del(latest_bpm_key(user)).await.unwrap();
}

#[tokio::test]
async fn only_the_newest_sample_of_a_batch_becomes_latest() {
    let Some(mut redis) = connect().await else {
        return;
    };
    let user = unique_user();

    let batch = [s(70, NOW - 3), s(90, NOW - 1), s(80, NOW - 2)];
    let newest = newest_sample(&batch).unwrap();
    let out = update_latest(&mut redis, &user, newest, NOW).await.unwrap();

    let expected = HeartRateReceived {
        user_id: user.clone(),
        bpm: 90,
        recorded_at: NOW - 1,
        received_at: NOW,
    };
    assert_eq!(out, LatestWrite::Written(expected.clone()));
    assert_eq!(cached(&mut redis, &user).await, Some(expected));
    cleanup(&mut redis, &user).await;
}

#[tokio::test]
async fn older_sample_does_not_overwrite_newer_cache() {
    let Some(mut redis) = connect().await else {
        return;
    };
    let user = unique_user();

    update_latest(&mut redis, &user, s(100, NOW), NOW)
        .await
        .unwrap();
    let out = update_latest(&mut redis, &user, s(55, NOW - 60), NOW)
        .await
        .unwrap();

    assert_eq!(out, LatestWrite::Superseded);
    let cur = cached(&mut redis, &user).await.unwrap();
    assert_eq!((cur.bpm, cur.recorded_at), (100, NOW));
    cleanup(&mut redis, &user).await;
}

#[tokio::test]
async fn equal_recorded_at_overwrites() {
    // Pulsoid truncates to whole seconds: two readings can share one.
    let Some(mut redis) = connect().await else {
        return;
    };
    let user = unique_user();

    update_latest(&mut redis, &user, s(100, NOW), NOW)
        .await
        .unwrap();
    let out = update_latest(&mut redis, &user, s(101, NOW), NOW)
        .await
        .unwrap();

    assert!(matches!(out, LatestWrite::Written(_)));
    assert_eq!(cached(&mut redis, &user).await.unwrap().bpm, 101);
    cleanup(&mut redis, &user).await;
}

#[tokio::test]
async fn newer_sample_overwrites_and_ttl_is_anchored_on_recorded_at() {
    let Some(mut redis) = connect().await else {
        return;
    };
    let user = unique_user();

    update_latest(&mut redis, &user, s(60, NOW - 100), NOW)
        .await
        .unwrap();
    let out = update_latest(&mut redis, &user, s(61, NOW - 10), NOW)
        .await
        .unwrap();
    assert!(matches!(out, LatestWrite::Written(_)));

    let ttl: i64 = redis.ttl(latest_bpm_key(&user)).await.unwrap();
    let expected = LATEST_BPM_TTL_SECS as i64 - 10;
    assert!(
        (expected - 2..=expected).contains(&ttl),
        "ttl {ttl}, expected ~{expected}"
    );
    cleanup(&mut redis, &user).await;
}

#[tokio::test]
async fn stale_sample_is_not_cached() {
    let Some(mut redis) = connect().await else {
        return;
    };
    let user = unique_user();

    let out = update_latest(
        &mut redis,
        &user,
        s(60, NOW - LATEST_BPM_TTL_SECS as i64),
        NOW,
    )
    .await
    .unwrap();

    assert_eq!(out, LatestWrite::Stale);
    assert_eq!(cached(&mut redis, &user).await, None);
}

#[tokio::test]
async fn unreadable_cached_value_is_replaced() {
    let Some(mut redis) = connect().await else {
        return;
    };
    let user = unique_user();

    let _: () = redis
        .set_ex(latest_bpm_key(&user), "not json", 60)
        .await
        .unwrap();
    let out = update_latest(&mut redis, &user, s(70, NOW), NOW)
        .await
        .unwrap();

    assert!(matches!(out, LatestWrite::Written(_)));
    assert_eq!(cached(&mut redis, &user).await.unwrap().bpm, 70);
    cleanup(&mut redis, &user).await;
}
