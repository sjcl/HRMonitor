use axum::Extension;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDate;
use common::time::unix_now_secs;
use std::sync::Arc;

use common::error::AppError;
use common::visibility::values::PRIVATE;

use common::access::ensure_active_member;
use common::auth::AuthenticatedUser;

use crate::AppState;
use crate::cache_control::finalized_json;
use crate::handlers::ingest::MAX_SAMPLE_AGE_SECS;
use crate::models::{
    DailyStatsQuery, DailyStatsResponse, GroupHeartRateResponse, GroupMinuteStatsResponse,
    HeartRateByDateQuery, HeartRateQuery, HeartRateResponse, MinuteStatsResponse,
};
use common::access::ViewableUserId;
use common::ingest::HISTORY_MAX_DELAY_SECS;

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

/// How long after its `recorded_at` a sample can still appear or change.
///
/// Two late paths bound it:
///
/// * the ingest API accepts back-fill up to [`MAX_SAMPLE_AGE_SECS`] (24 h);
/// * Pulsoid history goes through the JetStream work queue, which keeps an
///   unprocessed message up to [`HISTORY_MAX_DELAY_SECS`] (24 h; the stream's
///   `max_age` is capped to it at startup) before history-writer stores it.
///
/// 36 h = the larger of the two plus 12 h for what the stream's clock does not
/// see: Pulsoid's own measurement delay, time in the publisher's queue, the
/// writer's processing and the `heart_rate_1m` refresh (every minute) after a
/// database recovery. Anything whose whole range ends before
/// `now - FINALIZED_AFTER_SECS` is treated as immutable and may be cached
/// ([`finalized_json`]) for up to an hour.
///
/// Not a guarantee: a publisher cut off from JetStream for longer, or a DLQ
/// re-injection, can still store rows older than this. history-writer then
/// re-materializes `heart_rate_1m` for them explicitly, and an already cached
/// response is stale for at most its `max-age` (1 h, then revalidated by ETag).
pub const FINALIZED_AFTER_SECS: i64 = 36 * 60 * 60;

const _: () = assert!(
    FINALIZED_AFTER_SECS >= MAX_SAMPLE_AGE_SECS + 10 * 60
        && FINALIZED_AFTER_SECS >= HISTORY_MAX_DELAY_SECS + 10 * 60,
    "the finalized-cache boundary must cover every late-write path"
);

/// No zone's UTC offset is beyond ±14 h. Used to bound when a calendar day in
/// the *user's* timezone ends without looking the timezone up.
const MAX_UTC_OFFSET_SECS: i64 = 14 * 60 * 60;

/// Width of a `heart_rate_1m` bucket. A bucket that starts at `t` holds
/// samples up to `t + 59`.
const BUCKET_SECS: i64 = 60;

/// Whether every sample a range could contain has `recorded_at` before
/// `end_exclusive`, and that is long enough ago that nothing can change it.
fn is_finalized(end_exclusive: i64, now: i64) -> bool {
    end_exclusive.saturating_add(FINALIZED_AFTER_SECS) <= now
}

/// [`is_finalized`] for a `YYYY-MM-DD` in the viewed user's timezone. The day
/// ends at the next local midnight, which is at most [`MAX_UTC_OFFSET_SECS`]
/// after the next UTC midnight; using that bound means caching starts up to
/// a day later than strictly necessary, and never too early.
fn date_is_finalized(date: NaiveDate, now: i64) -> bool {
    let Some(next) = date.succ_opt() else {
        return false;
    };
    let next_utc_midnight = next.and_time(chrono::NaiveTime::MIN).and_utc().timestamp();
    is_finalized(next_utc_midnight + MAX_UTC_OFFSET_SECS, now)
}

/// [`is_finalized`] for a `heart_rate_1m` window `bucket <= end`: the last
/// bucket reaches a minute past `end`.
fn minute_window_is_finalized(end: i64, now: i64) -> bool {
    is_finalized(end.saturating_add(BUCKET_SECS), now)
}

/// Each capped query asks for `limit + 1` rows: getting the extra row back is
/// how the handler knows rows were cut. Which end it drops depends on which
/// side that endpoint keeps.
enum Keep {
    /// Rows are ascending and the earliest ones are kept: drop from the end.
    Oldest,
    /// Rows are ascending and the newest ones are kept: drop from the start.
    Newest,
}

/// Cut `rows` to `limit`; `true` if anything was dropped.
fn cap<T>(rows: &mut Vec<T>, limit: i64, keep: Keep) -> bool {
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
    truncated
}

fn mark_truncated(resp: &mut Response, truncated: bool) {
    if truncated {
        resp.headers_mut()
            .insert(RESULT_TRUNCATED_HEADER, HeaderValue::from_static("true"));
    }
}

fn capped_json<T: serde::Serialize>(mut rows: Vec<T>, limit: i64, keep: Keep) -> Response {
    let truncated = cap(&mut rows, limit, keep);
    let mut resp = Json(rows).into_response();
    mark_truncated(&mut resp, truncated);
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

/// `[start, end]` for a period-based query: `end` is `to` (clamped to now) or
/// now when absent, and `start = end - seconds`.
///
/// Bounding both sides lets TimescaleDB prune to the chunks (and, for
/// compressed chunks, the `user_id` segments) that overlap the window, so
/// looking at last month costs the same as looking at the last hour.
fn resolve_window(seconds: i64, to: Option<i64>) -> Result<(i64, i64), AppError> {
    resolve_window_at(seconds, to, unix_now_secs())
}

fn resolve_window_at(seconds: i64, to: Option<i64>, now: i64) -> Result<(i64, i64), AppError> {
    let end = match to {
        None => now,
        Some(t) if t <= 0 => {
            return Err(AppError::BadRequest(format!(
                "Invalid to: {t}, expected a positive Unix timestamp in seconds"
            )));
        }
        Some(t) => t.min(now),
    };
    Ok((end - seconds, end))
}

pub async fn list_heart_rates(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateQuery>,
) -> Result<Json<Vec<HeartRateResponse>>, AppError> {
    let seconds = parse_period(&params.period)?;
    let (from, end) = resolve_window(seconds, params.to)?;

    let records: Vec<HeartRateResponse> = sqlx::query_as(
        "SELECT bpm, EXTRACT(EPOCH FROM recorded_at)::BIGINT as timestamp
         FROM heart_rate_records
         WHERE user_id = $1
           AND recorded_at >= to_timestamp($2)
           AND recorded_at <= to_timestamp($4)
         ORDER BY recorded_at DESC
         LIMIT $3",
    )
    .bind(&user_id)
    .bind(from)
    // The window [from, end] is closed, so it holds up to seconds + 1 samples at 1 Hz.
    .bind(seconds + 1)
    .bind(end)
    .fetch_all(&state.db)
    .await?;

    Ok(Json(records))
}

pub async fn heart_rates_by_date(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateByDateQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let date = parse_date(&params.date)?;

    let mut records: Vec<HeartRateResponse> = sqlx::query_as(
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

    let truncated = cap(&mut records, MAX_BY_DATE_ROWS, Keep::Oldest);
    let mut resp = finalized_json(&records, date_is_finalized(date, unix_now_secs()), &headers);
    mark_truncated(&mut resp, truncated);
    Ok(resp)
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
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let date = parse_date(&params.date)?;

    // No GROUP BY: one aggregate row, dropped by HAVING when the day is empty
    // (or the user does not exist), so "no data" stays `null` as before.
    let record: Option<DailyStatsResponse> = sqlx::query_as(DAILY_STATS_SQL)
        .bind(&user_id)
        .bind(&params.date)
        .fetch_optional(&state.db)
        .await?;

    Ok(finalized_json(
        &record,
        date_is_finalized(date, unix_now_secs()),
        &headers,
    ))
}

pub async fn minute_stats(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let seconds = parse_period(&params.period)?;
    let now = unix_now_secs();
    let (from, end) = resolve_window_at(seconds, params.to, now)?;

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
           AND bucket <= to_timestamp($3)
         ORDER BY bucket",
    )
    .bind(&user_id)
    .bind(from)
    .bind(end)
    .fetch_all(&state.db)
    .await?;

    Ok(finalized_json(
        &records,
        minute_window_is_finalized(end, now),
        &headers,
    ))
}

pub async fn minute_stats_by_date(
    State(state): State<Arc<AppState>>,
    ViewableUserId(user_id): ViewableUserId,
    Query(params): Query<HeartRateByDateQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let date = parse_date(&params.date)?;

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

    Ok(finalized_json(
        &records,
        date_is_finalized(date, unix_now_secs()),
        &headers,
    ))
}

pub async fn group_heart_rates(
    State(state): State<Arc<AppState>>,
    Path(group_id): Path<String>,
    Extension(auth_user): Extension<AuthenticatedUser>,
    Query(params): Query<HeartRateQuery>,
) -> Result<Response, AppError> {
    let seconds = parse_group_raw_period(&params.period)?;
    let (from, end) = resolve_window(seconds, params.to)?;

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
               AND hr.recorded_at <= to_timestamp($6)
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
    .bind(end)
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
    let (from, end) = resolve_window(seconds, params.to)?;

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
           AND hm.bucket <= to_timestamp($5)
         ORDER BY hm.bucket",
    )
    .bind(&group_id)
    .bind(&auth_user.id)
    .bind(from)
    .bind(PRIVATE)
    .bind(end)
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

    const DAY: i64 = 86_400;

    #[test]
    fn finalized_only_after_the_backfill_limit_and_margin() {
        let now = 10 * DAY;
        assert!(is_finalized(now - FINALIZED_AFTER_SECS, now));
        assert!(!is_finalized(now - FINALIZED_AFTER_SECS + 1, now));
        assert!(
            !is_finalized(now - MAX_SAMPLE_AGE_SECS, now),
            "24h is not enough"
        );
        assert!(
            !is_finalized(now - HISTORY_MAX_DELAY_SECS - 10 * 60, now),
            "JetStream retention plus refresh is not final yet"
        );
        assert_eq!(FINALIZED_AFTER_SECS, 36 * 3600);
        assert!(!is_finalized(now, now));
        assert!(!is_finalized(i64::MAX, now), "no overflow");
    }

    #[test]
    fn minute_window_counts_the_last_buckets_minute() {
        let now = 10 * DAY;
        let end = now - FINALIZED_AFTER_SECS - BUCKET_SECS;
        assert!(minute_window_is_finalized(end, now));
        assert!(!minute_window_is_finalized(end + 1, now));
        // The default (`to` omitted) window ends now: never cacheable.
        assert!(!minute_window_is_finalized(now, now));
    }

    fn ts(y: i32, m: u32, d: u32, h: u32) -> i64 {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    #[test]
    fn a_date_is_finalized_once_its_latest_possible_end_is_old_enough() {
        let date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        // Latest local midnight anywhere: 2026-12-11 14:00 UTC.
        let latest_end = ts(2026, 12, 11, 14);
        assert!(!date_is_finalized(
            date,
            latest_end + FINALIZED_AFTER_SECS - 1
        ));
        assert!(date_is_finalized(date, latest_end + FINALIZED_AFTER_SECS));
        // Today and yesterday are never cacheable.
        assert!(!date_is_finalized(date, ts(2026, 12, 10, 12)));
        assert!(!date_is_finalized(date, ts(2026, 12, 11, 23)));
        assert!(!date_is_finalized(date, ts(2026, 12, 13, 1)));
        // 2026-12-11 14:00 + 36 h = 2026-12-13 02:00.
        assert!(date_is_finalized(date, ts(2026, 12, 13, 2)));
        assert!(date_is_finalized(date, ts(2026, 12, 14, 0)));
    }

    #[test]
    fn the_last_representable_date_is_never_finalized() {
        assert!(!date_is_finalized(NaiveDate::MAX, i64::MAX));
    }

    #[test]
    fn window_defaults_to_now() {
        assert_eq!(
            resolve_window_at(3600, None, 10_000).unwrap(),
            (6_400, 10_000)
        );
    }

    #[test]
    fn window_ends_at_a_past_to() {
        assert_eq!(
            resolve_window_at(600, Some(5_000), 10_000).unwrap(),
            (4_400, 5_000)
        );
    }

    #[test]
    fn window_clamps_a_future_to_to_now() {
        assert_eq!(
            resolve_window_at(600, Some(99_999), 10_000).unwrap(),
            (9_400, 10_000)
        );
    }

    #[test]
    fn window_rejects_non_positive_to() {
        for t in [0, -1] {
            assert!(matches!(
                resolve_window_at(600, Some(t), 10_000),
                Err(AppError::BadRequest(_))
            ));
        }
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
