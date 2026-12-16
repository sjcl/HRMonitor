//! History writes are idempotent on `(user_id, recorded_at)` and ordered by
//! `received_at` (microseconds).
//!
//! Exercises `common::ingest::insert_samples` (HTTP ingest) and
//! `insert_samples_multi` (the Pulsoid history path) against the unique index
//! `idx_hr_user_time`:
//!
//! * duplicates inside one statement must not fail it (`ON CONFLICT DO
//!   UPDATE` cannot touch a row twice) and resolve to the latest-received row;
//! * a re-delivery (same `received_at`) changes nothing;
//! * a write received earlier than the stored row never replaces it, so
//!   batches applied out of order converge on the same result.
//!
//! Needs `DATABASE_URL` pointing at a migrated database: skipped with a
//! message locally, required in CI. Inserts and removes its own users and rows.

use common::ingest::{HeartRateSample, HistoryRow, insert_samples, insert_samples_multi};

const US: i64 = 1_000_000;

async fn db() -> Option<sqlx::PgPool> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(u) if !u.trim().is_empty() => u,
        _ => {
            assert!(
                std::env::var("CI").is_err(),
                "DATABASE_URL must be set in CI: these tests are the only coverage of \
                 the history upsert's ordering rules"
            );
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

/// `(recorded_at secs, bpm, received_at µs)` of a user's rows, oldest first.
/// `EXTRACT(EPOCH ...)` is `numeric` (exact) since Postgres 14.
async fn rows_of(db: &sqlx::PgPool, user: &str) -> Vec<(i64, i32, i64)> {
    sqlx::query_as(
        "SELECT EXTRACT(EPOCH FROM recorded_at)::BIGINT, bpm,
                (EXTRACT(EPOCH FROM received_at) * 1000000)::BIGINT
         FROM heart_rate_records WHERE user_id = $1 ORDER BY recorded_at",
    )
    .bind(user)
    .fetch_all(db)
    .await
    .unwrap()
}

/// The row's physical version (`xmin`): changes on every UPDATE, even one that
/// writes identical values. Used to prove a re-delivery did not UPDATE.
async fn xmin_of(db: &sqlx::PgPool, user: &str, recorded_at: i64) -> String {
    sqlx::query_scalar(
        "SELECT xmin::text FROM heart_rate_records
         WHERE user_id = $1 AND recorded_at = to_timestamp($2)",
    )
    .bind(user)
    .bind(recorded_at)
    .fetch_one(db)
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

fn row(user: &str, recorded_at: i64, bpm: i32, received_at_us: i64) -> HistoryRow {
    HistoryRow {
        user_id: user.to_owned(),
        recorded_at,
        received_at_us,
        bpm,
    }
}

#[tokio::test]
async fn received_at_keeps_microseconds_and_api_seconds_are_unchanged() {
    let Some(db) = db().await else { return };
    let u = create_user(&db).await;
    let t = now(&db).await - 600;

    // Odd microsecond values, including ones a float8 round trip through
    // `to_timestamp(double)` would not preserve.
    let cases = [
        t * US + 1,
        t * US + 999_999,
        t * US + 123_457,
        (t + 1) * US + 500_000,
    ];
    let rows: Vec<HistoryRow> = cases
        .iter()
        .enumerate()
        .map(|(i, &rx)| row(&u, t + i as i64, 70, rx))
        .collect();
    assert_eq!(insert_samples_multi(&db, &rows).await.unwrap(), 4);
    let stored: Vec<i64> = rows_of(&db, &u).await.iter().map(|r| r.2).collect();
    assert_eq!(stored, cases);

    // recorded_at is still whole seconds, and the second-precision reads the
    // API and ws-gateway use see the same instant as before (floored).
    let (rec, rx_secs): (i64, i64) = sqlx::query_as(
        "SELECT EXTRACT(EPOCH FROM recorded_at)::BIGINT,
                FLOOR(EXTRACT(EPOCH FROM received_at))::BIGINT
         FROM heart_rate_records WHERE user_id = $1 ORDER BY recorded_at LIMIT 1 OFFSET 1",
    )
    .bind(&u)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(rec, t + 1);
    assert_eq!(rx_secs, t);
    let frac: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM heart_rate_records
         WHERE user_id = $1 AND recorded_at <> date_trunc('second', recorded_at)",
    )
    .bind(&u)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(frac, 0);

    cleanup(&db, vec![u]).await;
}

#[tokio::test]
async fn insert_samples_last_in_request_wins_and_later_requests_win() {
    let Some(db) = db().await else { return };
    let u = create_user(&db).await;
    let t = now(&db).await - 600;
    let rx1 = (t + 5) * US + 1;

    // Two readings in one second (Pulsoid truncates to seconds): one row, the
    // later reading, and the statement must not fail.
    let n = insert_samples(&db, &u, &[s(70, t), s(71, t), s(72, t + 1)], rx1)
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(rows_of(&db, &u).await, vec![(t, 71, rx1), (t + 1, 72, rx1)]);

    // The same request delivered again with the same receive time (only
    // possible internally) is a no-op.
    let before = xmin_of(&db, &u, t).await;
    let n = insert_samples(&db, &u, &[s(71, t), s(72, t + 1)], rx1)
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(xmin_of(&db, &u, t).await, before);

    // A client re-send is a *new* request with a later receive time: the
    // values stay, received_at moves forward (documented behaviour change:
    // it used to keep the first received_at).
    let rx2 = rx1 + 60 * US;
    let n = insert_samples(&db, &u, &[s(71, t), s(72, t + 1)], rx2)
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(rows_of(&db, &u).await, vec![(t, 71, rx2), (t + 1, 72, rx2)]);

    // A request received earlier than what is stored (e.g. a slow request
    // that committed last) does not roll the row back.
    let n = insert_samples(&db, &u, &[s(99, t)], rx1 + 1).await.unwrap();
    assert_eq!(n, 0);
    assert_eq!(rows_of(&db, &u).await[0], (t, 71, rx2));

    cleanup(&db, vec![u]).await;
}

#[tokio::test]
async fn insert_samples_multi_is_idempotent_per_user() {
    let Some(db) = db().await else { return };
    let a = create_user(&db).await;
    let b = create_user(&db).await;
    let t = now(&db).await - 600;

    // Same second for two users is two rows; the same second twice for one
    // user is one row (the later received), in a single statement.
    let rows = vec![
        row(&a, t, 60, t * US),
        row(&b, t, 100, t * US),
        row(&a, t, 61, t * US + 1),
        row(&a, t + 1, 62, (t + 1) * US),
    ];
    assert_eq!(insert_samples_multi(&db, &rows).await.unwrap(), 3);
    assert_eq!(
        rows_of(&db, &a).await,
        vec![(t, 61, t * US + 1), (t + 1, 62, (t + 1) * US)]
    );
    assert_eq!(rows_of(&db, &b).await, vec![(t, 100, t * US)]);

    // A re-delivered batch (writer retry after a commit it did not hear
    // about, JetStream redelivery): no rows, no UPDATE.
    let before = xmin_of(&db, &a, t).await;
    assert_eq!(insert_samples_multi(&db, &rows).await.unwrap(), 0);
    assert_eq!(xmin_of(&db, &a, t).await, before);
    assert_eq!(rows_of(&db, &a).await.len(), 2);
    assert_eq!(rows_of(&db, &b).await.len(), 1);

    cleanup(&db, vec![a, b]).await;
}

/// The A/B/C case: three readings of one second, received in order A, B, C
/// with BPM 80, 85, 80. Whatever order they reach the database in — one per
/// statement, as separate consumers would write them — the row ends as C.
#[tokio::test]
async fn every_processing_order_converges_on_the_latest_received() {
    let Some(db) = db().await else { return };
    let t = now(&db).await - 600;
    let base = (t + 1) * US;
    let events = [(80, base + 10), (85, base + 20), (80, base + 30)]; // A, B, C
    let orders: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let mut users = Vec::new();
    for order in orders {
        let u = create_user(&db).await;
        for &i in &order {
            let (bpm, rx) = events[i];
            insert_samples_multi(&db, &[row(&u, t, bpm, rx)])
                .await
                .unwrap();
        }
        assert_eq!(
            rows_of(&db, &u).await,
            vec![(t, 80, base + 30)],
            "order {order:?}"
        );
        // And applying any of them again afterwards changes nothing.
        let before = xmin_of(&db, &u, t).await;
        for (bpm, rx) in events {
            assert_eq!(
                insert_samples_multi(&db, &[row(&u, t, bpm, rx)])
                    .await
                    .unwrap(),
                0
            );
        }
        assert_eq!(xmin_of(&db, &u, t).await, before);
        users.push(u);
    }
    cleanup(&db, users).await;
}

/// Same-BPM newer reading must still advance the version: after A(80), C(80)
/// a late B(85) must lose. With the old `bpm IS DISTINCT FROM` guard, C would
/// have been skipped and B would have won.
#[tokio::test]
async fn same_bpm_newer_write_advances_received_at() {
    let Some(db) = db().await else { return };
    let u = create_user(&db).await;
    let t = now(&db).await - 600;
    insert_samples_multi(&db, &[row(&u, t, 80, t * US + 1)])
        .await
        .unwrap();
    assert_eq!(
        insert_samples_multi(&db, &[row(&u, t, 80, t * US + 3)])
            .await
            .unwrap(),
        1
    );
    assert_eq!(rows_of(&db, &u).await, vec![(t, 80, t * US + 3)]);
    insert_samples_multi(&db, &[row(&u, t, 85, t * US + 2)])
        .await
        .unwrap();
    assert_eq!(rows_of(&db, &u).await, vec![(t, 80, t * US + 3)]);
    cleanup(&db, vec![u]).await;
}

/// Several messages concatenated into one statement in arbitrary order: the
/// greatest received_at wins, not the last position.
#[tokio::test]
async fn out_of_order_rows_in_one_batch_and_across_batches() {
    let Some(db) = db().await else { return };
    let u = create_user(&db).await;
    let v = create_user(&db).await;
    let t = now(&db).await - 600;

    // In one statement: C, A, B (positions) → C wins.
    let batch = vec![
        row(&u, t, 80, t * US + 30),
        row(&u, t, 80, t * US + 10),
        row(&u, t, 85, t * US + 20),
        // A tie on received_at between two rows (cannot come from one
        // ReceiveClock) falls back to position: the later row.
        row(&v, t, 60, t * US + 5),
        row(&v, t, 61, t * US + 5),
    ];
    assert_eq!(insert_samples_multi(&db, &batch).await.unwrap(), 2);
    assert_eq!(rows_of(&db, &u).await, vec![(t, 80, t * US + 30)]);
    assert_eq!(rows_of(&db, &v).await, vec![(t, 61, t * US + 5)]);

    // Across statements, a mixed batch: older rows for an existing second are
    // ignored, newer ones apply, new seconds are inserted.
    let batch2 = vec![
        row(&u, t, 99, t * US + 29),
        row(&u, t + 1, 70, (t + 1) * US),
        row(&v, t, 62, t * US + 6),
    ];
    assert_eq!(insert_samples_multi(&db, &batch2).await.unwrap(), 2);
    assert_eq!(
        rows_of(&db, &u).await,
        vec![(t, 80, t * US + 30), (t + 1, 70, (t + 1) * US)]
    );
    assert_eq!(rows_of(&db, &v).await, vec![(t, 62, t * US + 6)]);

    cleanup(&db, vec![u, v]).await;
}

/// HTTP ingest and the Pulsoid path writing the same second: the later
/// receive time wins in both directions, and a tie keeps the stored row.
#[tokio::test]
async fn http_and_pulsoid_writes_are_ordered_by_receive_time() {
    let Some(db) = db().await else { return };
    let u = create_user(&db).await;
    let t = now(&db).await - 600;

    // Pulsoid row first, a later HTTP request replaces it.
    insert_samples_multi(&db, &[row(&u, t, 70, t * US + 100)])
        .await
        .unwrap();
    insert_samples(&db, &u, &[s(75, t)], t * US + 200)
        .await
        .unwrap();
    assert_eq!(rows_of(&db, &u).await, vec![(t, 75, t * US + 200)]);

    // A Pulsoid row received before that request, delivered after it, loses.
    insert_samples_multi(&db, &[row(&u, t, 71, t * US + 150)])
        .await
        .unwrap();
    assert_eq!(rows_of(&db, &u).await, vec![(t, 75, t * US + 200)]);

    // A different write with exactly the same receive time keeps the stored row.
    insert_samples_multi(&db, &[row(&u, t, 90, t * US + 200)])
        .await
        .unwrap();
    assert_eq!(rows_of(&db, &u).await, vec![(t, 75, t * US + 200)]);

    // Rows written before this change carry whole-second received_at; any
    // microsecond receive time within or after that second outranks them.
    sqlx::query(
        "UPDATE heart_rate_records SET received_at = to_timestamp($2)
         WHERE user_id = $1",
    )
    .bind(&u)
    .bind(t)
    .execute(&db)
    .await
    .unwrap();
    insert_samples_multi(&db, &[row(&u, t, 66, t * US + 1)])
        .await
        .unwrap();
    assert_eq!(rows_of(&db, &u).await, vec![(t, 66, t * US + 1)]);

    cleanup(&db, vec![u]).await;
}
