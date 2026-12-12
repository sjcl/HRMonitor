//! History writes are idempotent on `(user_id, recorded_at)`.
//!
//! Exercises `common::ingest::insert_samples` (HTTP ingest) and
//! `insert_samples_multi` (pulsoid-ingest's batch writer) against the unique
//! index `idx_hr_user_time`: duplicates inside one statement must not fail it
//! (`ON CONFLICT DO UPDATE` cannot touch a row twice), and re-sends must not
//! add rows.
//!
//! Runs only when `DATABASE_URL` points at a migrated database; inserts and
//! removes its own users and rows.

use common::ingest::{BatchRow, HeartRateSample, insert_samples, insert_samples_multi};

async fn db() -> Option<sqlx::PgPool> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(u) if !u.trim().is_empty() => u,
        _ => {
            eprintln!(
                "SKIP: DATABASE_URL is not set. Point it at a migrated database to \
                 run the heart-rate upsert tests."
            );
            return None;
        }
    };
    Some(
        sqlx::PgPool::connect(&url)
            .await
            .expect("DATABASE_URL is set but unreachable"),
    )
}

async fn create_user(db: &sqlx::PgPool) -> String {
    sqlx::query_scalar(
        "INSERT INTO users (id, display_name)
         VALUES ('test-upsert-' || gen_random_uuid()::text, 'upsert test')
         RETURNING id",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

async fn cleanup(db: &sqlx::PgPool, users: Vec<String>) {
    sqlx::query("DELETE FROM heart_rate_records WHERE user_id = ANY($1)")
        .bind(&users)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = ANY($1)")
        .bind(&users)
        .execute(db)
        .await
        .unwrap();
}

/// `(recorded_at, bpm, received_at)` of a user's rows, oldest first.
async fn rows_of(db: &sqlx::PgPool, user: &str) -> Vec<(i64, i32, i64)> {
    sqlx::query_as(
        "SELECT EXTRACT(EPOCH FROM recorded_at)::BIGINT, bpm,
                EXTRACT(EPOCH FROM received_at)::BIGINT
         FROM heart_rate_records WHERE user_id = $1 ORDER BY recorded_at",
    )
    .bind(user)
    .fetch_all(db)
    .await
    .unwrap()
}

async fn now(db: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM now())::BIGINT")
        .fetch_one(db)
        .await
        .unwrap()
}

fn s(bpm: i32, recorded_at: i64) -> HeartRateSample {
    HeartRateSample { bpm, recorded_at }
}

fn row(user: &str, recorded_at: i64, bpm: i32, received_at: i64) -> BatchRow {
    BatchRow {
        user_id: user.to_owned(),
        bpm,
        recorded_at,
        received_at,
    }
}

#[tokio::test]
async fn insert_samples_is_idempotent_and_last_in_batch_wins() {
    let Some(db) = db().await else { return };
    let u = create_user(&db).await;
    let t = now(&db).await - 600;

    // Two readings in one second (Pulsoid truncates to seconds): one row, the
    // later reading, and the statement must not fail.
    let n = insert_samples(&db, &u, &[s(70, t), s(71, t), s(72, t + 1)], t + 5)
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        rows_of(&db, &u).await,
        vec![(t, 71, t + 5), (t + 1, 72, t + 5)]
    );

    // An identical re-send (a client retry) writes nothing and keeps the
    // original received_at.
    let n = insert_samples(&db, &u, &[s(71, t), s(72, t + 1)], t + 60)
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(
        rows_of(&db, &u).await,
        vec![(t, 71, t + 5), (t + 1, 72, t + 5)]
    );

    // A different value for a stored second overwrites it; new seconds are
    // added.
    let n = insert_samples(&db, &u, &[s(90, t + 1), s(73, t + 2)], t + 70)
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        rows_of(&db, &u).await,
        vec![(t, 71, t + 5), (t + 1, 90, t + 70), (t + 2, 73, t + 70)]
    );

    cleanup(&db, vec![u]).await;
}

#[tokio::test]
async fn insert_samples_multi_is_idempotent_per_user() {
    let Some(db) = db().await else { return };
    let a = create_user(&db).await;
    let b = create_user(&db).await;
    let t = now(&db).await - 600;

    // Same second for two users is two rows; the same second twice for one
    // user is one row (the later), in a single statement.
    let rows = vec![
        row(&a, t, 60, t),
        row(&b, t, 100, t),
        row(&a, t, 61, t + 1),
        row(&a, t + 1, 62, t + 1),
    ];
    assert_eq!(insert_samples_multi(&db, &rows).await.unwrap(), 3);
    assert_eq!(
        rows_of(&db, &a).await,
        vec![(t, 61, t + 1), (t + 1, 62, t + 1)]
    );
    assert_eq!(rows_of(&db, &b).await, vec![(t, 100, t)]);

    // The batch writer retrying a flush that had in fact committed.
    assert_eq!(insert_samples_multi(&db, &rows).await.unwrap(), 0);
    assert_eq!(rows_of(&db, &a).await.len(), 2);
    assert_eq!(rows_of(&db, &b).await.len(), 1);

    cleanup(&db, vec![a, b]).await;
}
