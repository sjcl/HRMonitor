//! Shared helpers for the JetStream + TimescaleDB integration tests.
//!
//! Needs `NATS_URL` (a server with JetStream enabled) and `DATABASE_URL` (a
//! migrated database). Skipped with a message locally; in CI (`CI` set) a
//! missing variable fails the test instead of silently skipping it.
//! Every test uses its own prefixed stream / subject / consumer names and its
//! own users, and removes them afterwards, so tests run in parallel and never
//! touch the production `HR_HISTORY` stream.
#![allow(dead_code)]

use std::time::Duration;

use async_nats::jetstream;
use common::history::{HistoryNames, HistoryRow, StreamSettings};

pub const US: i64 = 1_000_000;

pub fn env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => {
            assert!(
                std::env::var("CI").is_err(),
                "{name} must be set in CI: the JetStream history tests must not be skipped"
            );
            eprintln!("SKIP: {name} is not set");
            None
        }
    }
}

pub struct Env {
    pub js: jetstream::Context,
    pub client: async_nats::Client,
    pub db: sqlx::PgPool,
    pub names: HistoryNames,
    pub settings: StreamSettings,
}

pub async fn setup() -> Option<Env> {
    let nats_url = env("NATS_URL")?;
    let db_url = env("DATABASE_URL")?;
    let client = async_nats::connect(&nats_url)
        .await
        .expect("NATS_URL is set but unreachable");
    let js = jetstream::new(client.clone());
    let db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&db_url)
        .await
        .expect("DATABASE_URL is set but unreachable");
    let mut b = [0u8; 6];
    rand::fill(&mut b);
    let prefix = format!(
        "T{}",
        b.iter().map(|x| format!("{x:02X}")).collect::<String>()
    );
    Some(Env {
        js,
        client,
        db,
        names: HistoryNames::prefixed(&prefix),
        settings: StreamSettings {
            max_bytes: 8 << 20,
            ..StreamSettings::default()
        },
    })
}

impl Env {
    pub async fn create_user(&self) -> String {
        sqlx::query_scalar(
            "INSERT INTO users (id, display_name)
             VALUES ('test-js-' || gen_random_uuid()::text, 'jetstream test')
             RETURNING id",
        )
        .fetch_one(&self.db)
        .await
        .unwrap()
    }

    pub async fn db_now(&self) -> i64 {
        sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM now())::BIGINT")
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    /// `(recorded_at, bpm, received_at_us)` rows of `user`.
    pub async fn rows_of(&self, user: &str) -> Vec<(i64, i32, i64)> {
        sqlx::query_as(
            "SELECT EXTRACT(EPOCH FROM recorded_at)::BIGINT, bpm,
                    (EXTRACT(EPOCH FROM received_at) * 1000000)::BIGINT
             FROM heart_rate_records WHERE user_id = $1 ORDER BY recorded_at",
        )
        .bind(user)
        .fetch_all(&self.db)
        .await
        .unwrap()
    }

    pub async fn count_of(&self, users: &[String]) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM heart_rate_records WHERE user_id = ANY($1)")
            .bind(users)
            .fetch_one(&self.db)
            .await
            .unwrap()
    }

    pub async fn stream_messages(&self, stream: &str) -> u64 {
        let mut s = self.js.get_stream(stream).await.unwrap();
        s.info().await.unwrap().state.messages
    }

    pub async fn cleanup(&self, users: Vec<String>) {
        sqlx::query("DELETE FROM heart_rate_records WHERE user_id = ANY($1)")
            .bind(&users)
            .execute(&self.db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM users WHERE id = ANY($1)")
            .bind(&users)
            .execute(&self.db)
            .await
            .unwrap();
        let _ = self.js.delete_stream(&self.names.stream).await;
        let _ = self.js.delete_stream(&self.names.dlq_stream).await;
    }
}

pub fn row(user: &str, recorded_at: i64, bpm: i32, received_at_us: i64) -> HistoryRow {
    HistoryRow {
        user_id: user.to_owned(),
        recorded_at,
        received_at_us,
        bpm,
    }
}

/// Poll `check` until it returns true or `timeout` passes.
pub async fn wait_until<F, Fut>(timeout: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
