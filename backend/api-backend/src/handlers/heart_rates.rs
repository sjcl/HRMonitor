use axum::Extension;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDate;
use common::time::unix_now_secs;
use std::sync::Arc;

use common::error::AppError;
use common::visibility::values::PRIVATE;

use common::access::ensure_active_member;
use common::auth::AuthenticatedUser;

use crate::AppState;
use crate::models::{
    DailyStatsQuery, DailyStatsResponse, GroupHeartRateResponse, GroupMinuteStatsResponse,
    HeartRateByDateQuery, HeartRateQuery, HeartRateResponse, MinuteStatsResponse,
};
use common::access::ViewableUserId;

/// Upper bound for `heart_rates_by_date`: one sample per second for a full day.
/// Pulsoid streams at about 1 Hz, so a real day fits; this only stops a
/// misbehaving source from turning one request into an unbounded response.
const MAX_BY_DATE_ROWS: i64 = 86_400;

/// Longest period `group_heart_rates` serves as raw samples. The SPA switches
/// to `/heart-rates/minute-stats` from 3h up; anything longer belongs there,
/// where the row count is bounded by minutes rather than samples.
const MAX_GROUP_RAW_PERIOD_SECS: i64 = 3600;

/// Row cap for `group_heart_rates`. Groups have no member limit, so even 1h of
/// 1 Hz data grows with group size (14+ sharing members already exceed this).
/// When it bites, the newest rows are kept: the realtime chart appends live
/// WebSocket data to the end, so the recent edge matters most.
const MAX_GROUP_RAW_ROWS: i64 = 50_000;

/// Set (to `true`) when a capped endpoint dropped rows to stay under its
/// limit. Absent otherwise. A header rather than a body field so the response
/// stays a plain JSON array for existing clients.
pub const RESULT_TRUNCATED_HEADER: HeaderName = HeaderName::from_static("x-result-truncated");

/// Each capped query asks for `limit + 1` rows: getting the extra row back is
/// how the handler knows rows were cut. Which end it drops depends on which
/// side that endpoint keeps.
enum Keep {
    /// Rows are ascending and the earliest ones are kept: drop from the end.
    Oldest,
    /// Rows are ascending and the newest ones are kept: drop from the start.
    Newest,
}

fn capped_json<T: serde::Serialize>(mut rows: Vec<T>, limit: i64, keep: Keep) -> Response {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let truncated = rows.len() > limit;
    if truncated {
        let excess = rows.len() - limit;
        match keep {
            Keep::Oldest => rows.truncate(limit),
            Keep::Newest => {
                rows.drain(..excess);
            }
        }
    }
    let mut resp = Json(rows).into_response();
    if truncated {
        resp.headers_mut()
            .insert(RESULT_TRUNCATED_HEADER, HeaderValue::from_static("true"));
    }
    resp
}

fn parse_date(s: &str) -> Result<NaiveDate, AppError> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| AppError::BadRequest(format!("Invalid date: {s}, expected YYYY-MM-DD")))
}

fn parse_period(s: &str) -> Result<i64, AppError> {
    match s {
        "10m" => Ok(600),
        "30m" => Ok(1800),
        "1h" => Ok(3600),
        "3h" => Ok(10800),
        "6h" => Ok(21600),
        "12h" => Ok(43200),
        "24h" => Ok(86400),
        _ => Err(AppError::BadRequest(format!(
            "Invalid period: {s}. Allowed: 10m, 30m, 1h, 3h, 6h, 12h, 24h"
        ))),
    }
}

pub async fn list_heart_rates(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateQuery>,
) -> Result<Json<Vec<HeartRateResponse>>, AppError> {
    let seconds = parse_period(&params.period)?;
    let now = unix_now_secs();
    let from = now - seconds;

    let records: Vec<HeartRateResponse> = sqlx::query_as(
        "SELECT bpm, EXTRACT(EPOCH FROM recorded_at)::BIGINT as timestamp
         FROM heart_rate_records
         WHERE user_id = $1 AND recorded_at >= to_timestamp($2)
         ORDER BY recorded_at DESC
         LIMIT $3",
    )
    .bind(&user_id)
    .bind(from)
    .bind(seconds)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(records))
}

pub async fn heart_rates_by_date(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateByDateQuery>,
) -> Result<Response, AppError> {
    parse_date(&params.date)?;

    let records: Vec<HeartRateResponse> = sqlx::query_as(
        "WITH tz AS (SELECT timezone FROM users WHERE id = $1)
         SELECT bpm, EXTRACT(EPOCH FROM recorded_at)::BIGINT as timestamp
         FROM heart_rate_records, tz
         WHERE user_id = $1
           AND recorded_at >= ($2::date::timestamp AT TIME ZONE tz.timezone)
           AND recorded_at <  (($2::date + INTERVAL '1 day')::timestamp AT TIME ZONE tz.timezone)
         ORDER BY recorded_at
         LIMIT $3",
    )
    .bind(&user_id)
    .bind(&params.date)
    .bind(MAX_BY_DATE_ROWS + 1)
    .fetch_all(&state.db)
    .await?;

    Ok(capped_json(records, MAX_BY_DATE_ROWS, Keep::Oldest))
}

fn parse_group_raw_period(s: &str) -> Result<i64, AppError> {
    let seconds = parse_period(s)?;
    if seconds > MAX_GROUP_RAW_PERIOD_SECS {
        return Err(AppError::BadRequest(format!(
            "Period {s} is too long for raw group heart rates (max 1h). \
             Use /api/groups/{{id}}/heart-rates/minute-stats instead"
        )));
    }
    Ok(seconds)
}

/// `$1` = user id, `$2` = `YYYY-MM-DD` in that user's timezone. Public so
/// the equivalence with the raw-table aggregation can be tested against a
/// real database (`tests/daily_stats.rs`).
pub const DAILY_STATS_SQL: &str = "WITH tz AS (SELECT timezone FROM users WHERE id = $1)
         SELECT
             $2::date::text AS day,
             ROUND(
                 SUM(ROUND((m.avg_bpm * m.sample_count)::numeric)) / SUM(m.sample_count),
                 1
             )::FLOAT8 AS avg_bpm,
             MIN(m.min_bpm) AS min_bpm,
             MAX(m.max_bpm) AS max_bpm,
             SUM(m.sample_count)::BIGINT AS count
         FROM heart_rate_1m m, tz
         WHERE m.user_id = $1
           AND m.bucket >= ($2::date::timestamp AT TIME ZONE tz.timezone)
           AND m.bucket <  (($2::date + INTERVAL '1 day')::timestamp AT TIME ZONE tz.timezone)
         HAVING COUNT(*) > 0";

/// One day's summary, read from the `heart_rate_1m` continuous aggregate:
/// at most 1,440 rows a day instead of up to 86,400 raw rows (and no
/// decompression of raw chunks for days older than a week).
///
/// Exactly equal to aggregating the raw rows:
/// * `heart_rate_1m.avg_bpm` is an unrounded `FLOAT8` of integer bpm, so
///   `ROUND(avg_bpm * sample_count)` recovers each minute's integer sum
///   (float error is many orders of magnitude below 0.5). Summing those in
///   `numeric` and dividing once gives the same value, and the same rounding
///   at .x5 boundaries, as `ROUND(AVG(bpm)::numeric, 1)` over the raw rows.
/// * Minute buckets never straddle a day boundary: every current UTC offset
///   is a whole number of minutes.
/// * The view has real-time aggregation on (`materialized_only = false`), so
///   today's not-yet-materialized minutes are included.
pub async fn daily_stats(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<DailyStatsQuery>,
) -> Result<Json<Option<DailyStatsResponse>>, AppError> {
    parse_date(&params.date)?;

    // No GROUP BY: one aggregate row, dropped by HAVING when the day is empty
    // (or the user does not exist), so "no data" stays `null` as before.
    let record: Option<DailyStatsResponse> = sqlx::query_as(DAILY_STATS_SQL)
        .bind(&user_id)
        .bind(&params.date)
        .fetch_optional(&state.db)
        .await?;

    Ok(Json(record))
}

pub async fn minute_stats(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateQuery>,
) -> Result<Json<Vec<MinuteStatsResponse>>, AppError> {
    let seconds = parse_period(&params.period)?;
    let now = unix_now_secs();
    let from = now - seconds;

    let records: Vec<MinuteStatsResponse> = sqlx::query_as(
        "SELECT
             EXTRACT(EPOCH FROM bucket)::BIGINT AS timestamp,
             avg_bpm,
             min_bpm,
             max_bpm,
             sample_count
         FROM heart_rate_1m
         WHERE user_id = $1
           AND bucket >= to_timestamp($2)
         ORDER BY bucket",
    )
    .bind(&user_id)
    .bind(from)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(records))
}

pub async fn minute_stats_by_date(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateByDateQuery>,
) -> Result<Json<Vec<MinuteStatsResponse>>, AppError> {
    parse_date(&params.date)?;

    let records: Vec<MinuteStatsResponse> = sqlx::query_as(
        "WITH tz AS (SELECT timezone FROM users WHERE id = $1)
         SELECT
             EXTRACT(EPOCH FROM bucket)::BIGINT AS timestamp,
             avg_bpm,
             min_bpm,
             max_bpm,
             sample_count
         FROM heart_rate_1m, tz
         WHERE user_id = $1
           AND bucket >= ($2::date::timestamp AT TIME ZONE tz.timezone)
           AND bucket <  (($2::date + INTERVAL '1 day')::timestamp AT TIME ZONE tz.timezone)
         ORDER BY bucket",
    )
    .bind(&user_id)
    .bind(&params.date)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(records))
}

pub async fn group_heart_rates(
    State(state): State<Arc<AppState>>,
    Path(group_id): Path<String>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Query(params): Query<HeartRateQuery>,
) -> Result<Response, AppError> {
    let seconds = parse_group_raw_period(&params.period)?;
    let now = unix_now_secs();
    let from = now - seconds;

    ensure_active_member(&state.db, &group_id, &auth_user.id).await?;

    let records: Vec<GroupHeartRateResponse> = sqlx::query_as(
        "SELECT user_id, bpm, timestamp FROM (
             SELECT hr.user_id,
                    hr.bpm,
                    hr.recorded_at,
                    EXTRACT(EPOCH FROM hr.recorded_at)::BIGINT AS timestamp
             FROM heart_rate_records hr
             JOIN group_members gm ON gm.user_id = hr.user_id
             JOIN users u ON u.id = gm.user_id
             WHERE gm.group_id = $1
               AND gm.status = 'active'
               AND (gm.sharing = true OR gm.user_id = $2)
               AND (u.heart_rate_visibility != $4 OR gm.user_id = $2)
               AND hr.recorded_at >= to_timestamp($3)
             ORDER BY hr.recorded_at DESC
             LIMIT $5
         ) newest
         ORDER BY recorded_at",
    )
    .bind(&group_id)
    .bind(&auth_user.id)
    .bind(from)
    .bind(PRIVATE)
    .bind(MAX_GROUP_RAW_ROWS + 1)
    .fetch_all(&state.db)
    .await?;

    Ok(capped_json(records, MAX_GROUP_RAW_ROWS, Keep::Newest))
}

pub async fn group_minute_stats(
    State(state): State<Arc<AppState>>,
    Path(group_id): Path<String>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Query(params): Query<HeartRateQuery>,
) -> Result<Json<Vec<GroupMinuteStatsResponse>>, AppError> {
    let seconds = parse_period(&params.period)?;
    let now = unix_now_secs();
    let from = now - seconds;

    ensure_active_member(&state.db, &group_id, &auth_user.id).await?;

    let records: Vec<GroupMinuteStatsResponse> = sqlx::query_as(
        "SELECT hm.user_id,
                EXTRACT(EPOCH FROM hm.bucket)::BIGINT AS timestamp,
                hm.avg_bpm,
                hm.min_bpm,
                hm.max_bpm,
                hm.sample_count
         FROM heart_rate_1m hm
         JOIN group_members gm ON gm.user_id = hm.user_id
         JOIN users u ON u.id = gm.user_id
         WHERE gm.group_id = $1
           AND gm.status = 'active'
           AND (gm.sharing = true OR gm.user_id = $2)
           AND (u.heart_rate_visibility != $4 OR gm.user_id = $2)
           AND hm.bucket >= to_timestamp($3)
         ORDER BY hm.bucket",
    )
    .bind(&group_id)
    .bind(&auth_user.id)
    .bind(from)
    .bind(PRIVATE)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(records))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body_of(resp: Response) -> Vec<i32> {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn capped_json_without_truncation_has_no_header() {
        let resp = capped_json(vec![1, 2, 3], 3, Keep::Oldest);
        assert!(resp.headers().get(RESULT_TRUNCATED_HEADER).is_none());
        assert_eq!(body_of(resp).await, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn capped_json_keep_oldest_drops_the_end() {
        let resp = capped_json(vec![1, 2, 3, 4], 3, Keep::Oldest);
        assert_eq!(resp.headers()[RESULT_TRUNCATED_HEADER], "true");
        assert_eq!(body_of(resp).await, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn capped_json_keep_newest_drops_the_start() {
        let resp = capped_json(vec![1, 2, 3, 4], 3, Keep::Newest);
        assert_eq!(resp.headers()[RESULT_TRUNCATED_HEADER], "true");
        assert_eq!(body_of(resp).await, vec![2, 3, 4]);
    }

    #[test]
    fn group_raw_period_accepts_up_to_one_hour() {
        assert_eq!(parse_group_raw_period("10m").unwrap(), 600);
        assert_eq!(parse_group_raw_period("30m").unwrap(), 1800);
        assert_eq!(parse_group_raw_period("1h").unwrap(), 3600);
    }

    #[test]
    fn group_raw_period_rejects_longer_periods() {
        for p in ["3h", "6h", "12h", "24h"] {
            match parse_group_raw_period(p) {
                Err(AppError::BadRequest(msg)) => assert!(msg.contains("minute-stats"), "{msg}"),
                other => panic!("{p}: expected BadRequest, got {other:?}"),
            }
        }
    }

    #[test]
    fn group_raw_period_still_rejects_unknown_periods() {
        assert!(matches!(
            parse_group_raw_period("2h"),
            Err(AppError::BadRequest(_))
        ));
    }
}
