//! `daily-stats` from `heart_rate_1m` must equal aggregating the raw rows.
//!
//! Also exercises `common::ingest::insert_samples_multi` (several users in one
//! statement), which is how pulsoid-ingest now writes history.
//!
//! Needs `DATABASE_URL` pointing at a migrated database (skipped locally,
//! required in CI); inserts and
//! removes its own users and rows.

use api_backend::handlers::heart_rates::DAILY_STATS_SQL;
use api_backend::models::DailyStatsResponse;
use common::ingest::{HistoryRow, insert_samples_multi};

/// The query `daily_stats` used before it moved to the aggregate: the
/// reference the new one must match.
const RAW_DAILY_STATS_SQL: &str = "WITH tz AS (SELECT timezone FROM users WHERE id = $1)
     SELECT
         (time_bucket(INTERVAL '1 day', r.recorded_at, timezone => tz.timezone)
             AT TIME ZONE tz.timezone)::date::text AS day,
         ROUND(AVG(r.bpm)::numeric, 1)::FLOAT8 AS avg_bpm,
         MIN(r.bpm) AS min_bpm,
         MAX(r.bpm) AS max_bpm,
         COUNT(*)::BIGINT AS count
     FROM heart_rate_records r, tz
     WHERE r.user_id = $1
       AND r.recorded_at >= ($2::date::timestamp AT TIME ZONE tz.timezone)
       AND r.recorded_at <  (($2::date + INTERVAL '1 day')::timestamp AT TIME ZONE tz.timezone)
     GROUP BY 1";

/// A non-whole-hour offset, so a day boundary is not an hour boundary in UTC.
const TZ: &str = "Asia/Kolkata";

async fn db() -> Option<sqlx::PgPool> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(u) if !u.trim().is_empty() => u,
        _ => {
            assert!(
                std::env::var("CI").is_err(),
                "DATABASE_URL must be set in CI: daily-stats must match the raw rows"
            );
            eprintln!(
                "SKIP: DATABASE_URL is not set. Point it at a migrated database to \
                 run the daily-stats equivalence tests."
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
        "INSERT INTO users (id, display_name, timezone)
         VALUES ('test-daily-' || gen_random_uuid()::text, 'daily stats test', $1)
         RETURNING id",
    )
    .bind(TZ)
    .fetch_one(db)
    .await
    .unwrap()
}

/// Materialize the aggregate over `[from, to)` (unix seconds), as the refresh
/// policy would. Needed because rows inserted into an already-materialized
/// range are invisible to the aggregate until a refresh covers them.
async fn refresh(db: &sqlx::PgPool, from: i64, to: i64) {
    sqlx::query(
        "CALL refresh_continuous_aggregate('heart_rate_1m', to_timestamp($1), to_timestamp($2))",
    )
    .bind(from)
    .bind(to)
    .execute(db)
    .await
    .unwrap();
}

async fn stats(
    db: &sqlx::PgPool,
    sql: &'static str,
    user: &str,
    day: &str,
) -> Option<DailyStatsResponse> {
    sqlx::query_as(sql)
        .bind(user)
        .bind(day)
        .fetch_optional(db)
        .await
        .unwrap()
}

fn row(user: &str, recorded_at: i64, bpm: i32) -> HistoryRow {
    HistoryRow {
        user_id: user.to_owned(),
        bpm,
        recorded_at,
        received_at_us: recorded_at * 1_000_000,
    }
}

#[tokio::test]
async fn aggregate_daily_stats_match_the_raw_rows() {
    let Some(db) = db().await else { return };
    let a = create_user(&db).await;
    let b = create_user(&db).await;

    // Three days back: inside the uncompressed week, and fully materializable.
    let (day, day_start): (String, i64) = sqlx::query_as(
        "SELECT d::text, EXTRACT(EPOCH FROM (d::timestamp AT TIME ZONE $1))::BIGINT
         FROM (SELECT ((now() AT TIME ZONE $1)::date - 3) AS d) x",
    )
    .bind(TZ)
    .fetch_one(&db)
    .await
    .unwrap();
    let day_end = day_start + 86_400;

    // Inside the day: 72, 73, 72, 72 → mean 72.25, which must round half away
    // from zero to 72.3 exactly as `ROUND(AVG(bpm)::numeric, 1)` does — the
    // case a float average could get wrong. Two of them share a minute.
    let rows = vec![
        row(&a, day_start - 1, 200), // previous day
        row(&a, day_start, 72),
        row(&a, day_start + 1, 73),
        row(&a, day_start + 70, 72),
        row(&a, day_end - 1, 72),
        row(&a, day_end, 30), // next day
        // Another user in the same statement must not leak into `a`.
        row(&b, day_start + 10, 150),
        row(&b, day_start + 20, 151),
    ];
    let inserted = insert_samples_multi(&db, &rows).await.unwrap();
    assert_eq!(inserted, rows.len() as u64);
    assert_eq!(insert_samples_multi(&db, &[]).await.unwrap(), 0);

    refresh(&db, day_start - 3_600, day_end + 3_600).await;

    for user in [&a, &b] {
        let raw = stats(&db, RAW_DAILY_STATS_SQL, user, &day).await.unwrap();
        let agg = stats(&db, DAILY_STATS_SQL, user, &day).await.unwrap();
        assert_eq!(agg.day, raw.day);
        assert_eq!(agg.avg_bpm, raw.avg_bpm, "avg for {user}");
        assert_eq!(agg.min_bpm, raw.min_bpm);
        assert_eq!(agg.max_bpm, raw.max_bpm);
        assert_eq!(agg.count, raw.count);
    }

    let agg = stats(&db, DAILY_STATS_SQL, &a, &day).await.unwrap();
    assert_eq!(agg.day, day);
    assert_eq!(agg.avg_bpm, 72.3);
    assert_eq!((agg.min_bpm, agg.max_bpm, agg.count), (72, 73, 4));

    // A day with no data is `null`, as before.
    let empty_day: String = sqlx::query_scalar("SELECT ($1::date - 1)::text")
        .bind(&day)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(
        stats(&db, RAW_DAILY_STATS_SQL, &b, &empty_day)
            .await
            .is_none()
    );
    assert!(stats(&db, DAILY_STATS_SQL, &b, &empty_day).await.is_none());

    // Cleanup, then re-materialize so no aggregate rows outlive the raw ones.
    sqlx::query("DELETE FROM heart_rate_records WHERE user_id = ANY($1)")
        .bind(vec![a.clone(), b.clone()])
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = ANY($1)")
        .bind(vec![a, b])
        .execute(&db)
        .await
        .unwrap();
    refresh(&db, day_start - 3_600, day_end + 3_600).await;
}
