//! The one write path for heart-rate samples.
//!
//! Every source of heart-rate data (the Pulsoid WebSocket worker, the
//! token-authenticated `POST /api/ingest/heart-rates`) goes through
//! [`record_samples`], so history, the `latest_bpm` cache and the live
//! `hr.received` notification are updated under one set of rules:
//!
//! 1. **History** — every sample is written to `heart_rate_records` in a
//!    single `UNNEST` statement. This is the only step whose failure loses data,
//!    so it runs first and its error is returned. The write is idempotent:
//!    `(user_id, recorded_at)` is unique, so a re-sent sample updates its row
//!    instead of adding a second one (see [`insert_samples`]).
//! 2. **Latest** — only the newest sample of the batch is considered for
//!    `latest_bpm`, and only if (a) it is not already older than
//!    [`LATEST_BPM_TTL_SECS`](crate::redis_keys::LATEST_BPM_TTL_SECS) and (b) the
//!    cached value is not newer than it. (b) is checked and written atomically
//!    in Redis ([`UPDATE_LATEST_SCRIPT`]), so a client back-filling the past
//!    can never roll the live value backwards, whatever order requests land in.
//! 3. **Live** — `hr.received` is published when step 2 wrote, and also when
//!    step 2 could not get an answer from Redis (error, or no reply within
//!    [`LATEST_BPM_REDIS_TIMEOUT`]). It is *not* published when step 2 said
//!    `Stale` (decided locally, before Redis) or `Superseded` (Redis answered
//!    that it holds something newer). Best-effort: the next sample refreshes
//!    live state.
//!
//! The cache is best-effort, the live stream is not: a slow or dead Redis
//! must not stop viewers from seeing heart rates, nor hold up a Pulsoid read
//! loop. While Redis is failing, the ordering guarantee of (b) is gone, so
//! ws-gateway also refuses, per socket, to send a `recorded_at` older than the
//! one it last sent for that user.
//!
//! pulsoid-ingest runs steps 2–3 per frame through [`record_live`] and defers
//! step 1 to a shared batch writer that flushes rows of many users at once
//! with [`insert_samples_multi`]. The HTTP ingest keeps the all-in-one
//! [`record_samples`]: a client's batch is already a batch, and it must learn
//! whether its history was stored.

use std::time::Duration;

use sqlx::PgPool;
use tokio::time::timeout;

use crate::messages::{HeartRateReceived, subjects};
use crate::redis_keys::{latest_bpm_key, latest_bpm_ttl_secs, serialize_latest_bpm};

/// Upper bound on the `hr.received` publish. The publish is a hint; it must not
/// hold up the caller (a WebSocket read loop, an HTTP response).
pub const HR_RECEIVED_PUBLISH_TIMEOUT: Duration = Duration::from_millis(100);

/// Upper bound on the `latest_bpm` compare-and-set. The connection manager's
/// own response timeout (2 s) is sized for request handlers; a Pulsoid read
/// loop handles about one frame a second and cannot wait that long on a cache.
/// Past this the write is abandoned and the sample is published anyway.
pub const LATEST_BPM_REDIS_TIMEOUT: Duration = Duration::from_millis(200);

/// A single heart-rate measurement, already validated by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartRateSample {
    pub bpm: i32,
    /// Unix seconds.
    pub recorded_at: i64,
}

/// What happened to `latest_bpm` / `hr.received` for a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatestOutcome {
    /// The cache was updated and a live notification was attempted.
    Updated,
    /// Redis failed or did not answer in time, so whether the cache holds
    /// something newer is unknown; a live notification was attempted anyway.
    Degraded,
    /// The newest sample is older than the cache TTL; history only.
    Stale,
    /// The cache already holds a newer measurement; history only.
    Superseded,
    /// The batch was empty; nothing was touched.
    Empty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordOutcome {
    /// History rows inserted or changed. Less than the batch size when it
    /// re-sends samples already stored, or repeats a `recorded_at`.
    pub inserted: u64,
    pub latest: LatestOutcome,
}

/// Why the `latest_bpm` compare-and-set produced no answer.
#[derive(Debug)]
pub enum LatestCacheError {
    Redis(redis::RedisError),
    /// No reply within [`LATEST_BPM_REDIS_TIMEOUT`]. The command may still run
    /// later; that is harmless, it is the same compare-and-set.
    Timeout,
}

impl LatestCacheError {
    /// Fixed metric label.
    pub fn as_label(&self) -> &'static str {
        match self {
            LatestCacheError::Redis(_) => "error",
            LatestCacheError::Timeout => "timeout",
        }
    }
}

impl std::fmt::Display for LatestCacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LatestCacheError::Redis(e) => write!(f, "latest_bpm Redis write failed: {e}"),
            LatestCacheError::Timeout => write!(
                f,
                "latest_bpm Redis write timed out after {} ms",
                LATEST_BPM_REDIS_TIMEOUT.as_millis()
            ),
        }
    }
}

impl std::error::Error for LatestCacheError {}

/// The `latest_bpm` store. Implemented by Redis; a seam so the live-path rules
/// in [`record_live`] can be tested against failing and hanging stores.
pub trait LatestCache {
    /// Run [`UPDATE_LATEST_SCRIPT`] for `update`: `Ok(true)` if written,
    /// `Ok(false)` if the stored value is strictly newer.
    fn compare_and_set(
        &mut self,
        update: &HeartRateReceived,
        ttl_secs: u64,
    ) -> impl Future<Output = Result<bool, redis::RedisError>> + Send;
}

impl LatestCache for redis::aio::ConnectionManager {
    async fn compare_and_set(
        &mut self,
        update: &HeartRateReceived,
        ttl_secs: u64,
    ) -> Result<bool, redis::RedisError> {
        let written: i64 = redis::Script::new(UPDATE_LATEST_SCRIPT)
            .key(latest_bpm_key(&update.user_id))
            .arg(serialize_latest_bpm(update))
            .arg(update.recorded_at)
            .arg(ttl_secs)
            .invoke_async(self)
            .await?;
        Ok(written == 1)
    }
}

/// Where `hr.received` goes. Implemented by NATS; a seam for tests like
/// [`LatestCache`].
pub trait LivePublisher {
    /// Best-effort and time-bounded: never fails, never blocks for long.
    fn publish_hr_received(&self, update: &HeartRateReceived) -> impl Future<Output = ()> + Send;
}

impl LivePublisher for async_nats::Client {
    async fn publish_hr_received(&self, update: &HeartRateReceived) {
        publish_hr_received(self, update).await;
    }
}

/// Compare-and-set for `latest_bpm`.
///
/// `KEYS[1]` = latest_bpm key, `ARGV[1]` = JSON value, `ARGV[2]` = its
/// `recorded_at`, `ARGV[3]` = TTL in seconds. Returns 1 if written, 0 if the
/// cached value is strictly newer.
///
/// An *equal* `recorded_at` overwrites: Pulsoid timestamps are truncated to
/// whole seconds, so two genuine readings can share one, and the later frame
/// must still reach live viewers. An unreadable cached value (foreign shape,
/// manual edit) is overwritten rather than allowed to block updates forever.
pub const UPDATE_LATEST_SCRIPT: &str = r#"
local cur = redis.call('GET', KEYS[1])
if cur then
  local ok, decoded = pcall(cjson.decode, cur)
  if ok and type(decoded) == 'table' then
    local cur_at = tonumber(decoded['recorded_at'])
    if cur_at and cur_at > tonumber(ARGV[2]) then
      return 0
    end
  end
end
redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[3])
return 1
"#;

/// The sample that may become `latest_bpm`: greatest `recorded_at`, and among
/// equals the last one in the batch (the order the client produced them in).
pub fn newest_sample(samples: &[HeartRateSample]) -> Option<HeartRateSample> {
    samples.iter().copied().max_by_key(|s| s.recorded_at)
}

/// Record a batch of samples for `user_id`. See the module docs for the rules.
///
/// `now` is unix seconds; it becomes `received_at` and anchors the staleness
/// check. An empty batch is a no-op. Only the history write can fail: a Redis
/// problem shows up as [`LatestOutcome::Degraded`].
pub async fn record_samples(
    db: &PgPool,
    nats: &async_nats::Client,
    redis: &mut redis::aio::ConnectionManager,
    user_id: &str,
    samples: &[HeartRateSample],
    now: i64,
) -> Result<RecordOutcome, sqlx::Error> {
    let Some(newest) = newest_sample(samples) else {
        return Ok(RecordOutcome {
            inserted: 0,
            latest: LatestOutcome::Empty,
        });
    };

    let inserted = insert_samples(db, user_id, samples, now).await?;

    let latest = record_live(nats, redis, user_id, newest, now).await;

    Ok(RecordOutcome { inserted, latest })
}

/// Steps 2 and 3 alone: offer `sample` as the live value and, unless it is
/// stale or Redis holds something newer, publish `hr.received`.
///
/// For callers that persist history on their own schedule (pulsoid-ingest's
/// batch writer). Infallible: a Redis error or timeout is logged, counted in
/// `latest_bpm_cache_failures_total` and degrades to publishing without the
/// cache ([`LatestOutcome::Degraded`]). Bounded by
/// [`LATEST_BPM_REDIS_TIMEOUT`] + [`HR_RECEIVED_PUBLISH_TIMEOUT`].
pub async fn record_live<P, C>(
    nats: &P,
    redis: &mut C,
    user_id: &str,
    sample: HeartRateSample,
    now: i64,
) -> LatestOutcome
where
    P: LivePublisher + ?Sized,
    C: LatestCache + ?Sized,
{
    match update_latest(redis, user_id, sample, now).await {
        Ok(LatestWrite::Written(update)) => {
            nats.publish_hr_received(&update).await;
            LatestOutcome::Updated
        }
        Err(e) => {
            metrics::counter!("latest_bpm_cache_failures_total", "reason" => e.as_label())
                .increment(1);
            tracing::warn!(
                user_id = %user_id,
                recorded_at = sample.recorded_at,
                "{e}; publishing hr.received without the cache"
            );
            nats.publish_hr_received(&live_update(user_id, sample, now))
                .await;
            LatestOutcome::Degraded
        }
        Ok(LatestWrite::Stale) => {
            tracing::info!(
                user_id = %user_id,
                recorded_at = sample.recorded_at,
                now,
                age_secs = now - sample.recorded_at,
                "skipping latest_bpm SET and hr.received publish for stale measurement"
            );
            LatestOutcome::Stale
        }
        Ok(LatestWrite::Superseded) => {
            tracing::debug!(
                user_id = %user_id,
                recorded_at = sample.recorded_at,
                "latest_bpm already holds a newer measurement; history only"
            );
            LatestOutcome::Superseded
        }
    }
}

fn live_update(user_id: &str, sample: HeartRateSample, now: i64) -> HeartRateReceived {
    HeartRateReceived {
        user_id: user_id.to_string(),
        bpm: sample.bpm,
        recorded_at: sample.recorded_at,
        received_at: now,
    }
}

/// Upsert one user's samples into `heart_rate_records` with one statement.
///
/// Idempotent on `(user_id, recorded_at)` (unique index `idx_hr_user_time`):
///
/// * Within the batch, the **last** sample of each `recorded_at` wins.
///   `INSERT ... ON CONFLICT DO UPDATE` refuses to touch one row twice in a
///   statement, and Pulsoid truncates timestamps to whole seconds, so a batch
///   can legitimately carry two readings of one second. `WITH ORDINALITY` +
///   `DISTINCT ON ... ORDER BY ord DESC` keeps the later one — the same rule
///   as [`newest_sample`] and the `latest_bpm` script.
/// * Against stored rows, a different `bpm` overwrites (later wins again); an
///   identical re-send is a no-op, so a retry keeps the original
///   `received_at` and does not invalidate `heart_rate_1m`.
///
/// Returns the number of rows inserted or changed, which can be less than
/// `samples.len()`.
pub async fn insert_samples(
    db: &PgPool,
    user_id: &str,
    samples: &[HeartRateSample],
    now: i64,
) -> Result<u64, sqlx::Error> {
    let recorded: Vec<i64> = samples.iter().map(|s| s.recorded_at).collect();
    let bpms: Vec<i32> = samples.iter().map(|s| s.bpm).collect();
    let result = sqlx::query(
        "INSERT INTO heart_rate_records (user_id, recorded_at, bpm, received_at)
         SELECT DISTINCT ON (s.recorded_at)
                $1, to_timestamp(s.recorded_at), s.bpm, to_timestamp($4)
         FROM UNNEST($2::int8[], $3::int4[]) WITH ORDINALITY AS s(recorded_at, bpm, ord)
         ORDER BY s.recorded_at, s.ord DESC
         ON CONFLICT (user_id, recorded_at) DO UPDATE
           SET bpm = EXCLUDED.bpm, received_at = EXCLUDED.received_at
           WHERE heart_rate_records.bpm IS DISTINCT FROM EXCLUDED.bpm",
    )
    .bind(user_id)
    .bind(&recorded)
    .bind(&bpms)
    .bind(now)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// One history row of any user, for [`insert_samples_multi`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRow {
    pub user_id: String,
    pub bpm: i32,
    /// Unix seconds.
    pub recorded_at: i64,
    /// Unix seconds: when the sample reached us, not when it was flushed.
    pub received_at: i64,
}

/// Upsert rows of possibly many users with one statement.
///
/// Same shape and idempotence rules as [`insert_samples`] (last row of each
/// `(user_id, recorded_at)` in the slice wins; identical re-sends are no-ops)
/// but with per-row `user_id` and `received_at`, so a writer shared by every
/// Pulsoid worker can flush them all in one round-trip, and can retry a flush
/// whose outcome it did not learn without duplicating history. An empty slice
/// is a no-op.
pub async fn insert_samples_multi(db: &PgPool, rows: &[BatchRow]) -> Result<u64, sqlx::Error> {
    if rows.is_empty() {
        return Ok(0);
    }
    let mut user_ids: Vec<&str> = Vec::with_capacity(rows.len());
    let mut recorded: Vec<i64> = Vec::with_capacity(rows.len());
    let mut bpms: Vec<i32> = Vec::with_capacity(rows.len());
    let mut received: Vec<i64> = Vec::with_capacity(rows.len());
    for r in rows {
        user_ids.push(&r.user_id);
        recorded.push(r.recorded_at);
        bpms.push(r.bpm);
        received.push(r.received_at);
    }
    let result = sqlx::query(
        "INSERT INTO heart_rate_records (user_id, recorded_at, bpm, received_at)
         SELECT DISTINCT ON (s.user_id, s.recorded_at)
                s.user_id, to_timestamp(s.recorded_at), s.bpm, to_timestamp(s.received_at)
         FROM UNNEST($1::text[], $2::int8[], $3::int4[], $4::int8[]) WITH ORDINALITY
           AS s(user_id, recorded_at, bpm, received_at, ord)
         ORDER BY s.user_id, s.recorded_at, s.ord DESC
         ON CONFLICT (user_id, recorded_at) DO UPDATE
           SET bpm = EXCLUDED.bpm, received_at = EXCLUDED.received_at
           WHERE heart_rate_records.bpm IS DISTINCT FROM EXCLUDED.bpm",
    )
    .bind(&user_ids)
    .bind(&recorded)
    .bind(&bpms)
    .bind(&received)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Result of [`update_latest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestWrite {
    Written(HeartRateReceived),
    Stale,
    Superseded,
}

/// Write `sample` to `latest_bpm` unless it is stale or older than the cached
/// value. Atomic in Redis; see [`UPDATE_LATEST_SCRIPT`].
///
/// Staleness is decided locally, before Redis is contacted, so a stale sample
/// is `Stale` even while Redis is down. The Redis round-trip is bounded by
/// [`LATEST_BPM_REDIS_TIMEOUT`].
///
/// ws-gateway's snapshot and self-heal read from here, so this is still the
/// latest state viewers converge to once Redis is healthy.
pub async fn update_latest<C>(
    redis: &mut C,
    user_id: &str,
    sample: HeartRateSample,
    now: i64,
) -> Result<LatestWrite, LatestCacheError>
where
    C: LatestCache + ?Sized,
{
    // Anchored on `recorded_at`, not `now`: a measurement already older than
    // the TTL must not become "latest". Future timestamps get the full TTL.
    let Some(ttl) = latest_bpm_ttl_secs(now, sample.recorded_at) else {
        return Ok(LatestWrite::Stale);
    };

    let update = live_update(user_id, sample, now);

    let written = timeout(
        LATEST_BPM_REDIS_TIMEOUT,
        redis.compare_and_set(&update, ttl),
    )
    .await
    .map_err(|_| LatestCacheError::Timeout)?
    .map_err(LatestCacheError::Redis)?;

    Ok(if written {
        LatestWrite::Written(update)
    } else {
        LatestWrite::Superseded
    })
}

/// Best-effort, time-bounded publish on `hr.received.<user_id>`.
pub async fn publish_hr_received(nats: &async_nats::Client, update: &HeartRateReceived) {
    let subject = match subjects::hr_received_for(&update.user_id) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(user_id = %update.user_id, "Dropped hr.received publish: user_id {e}");
            return;
        }
    };
    let payload = match serde_json::to_vec(update) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(user_id = %update.user_id, "Failed to serialize hr.received: {e}");
            return;
        }
    };

    match tokio::time::timeout(
        HR_RECEIVED_PUBLISH_TIMEOUT,
        nats.publish(subject, payload.into()),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(
                user_id = %update.user_id,
                "Dropped hr.received publish (best-effort, next sample will refresh live state): {e}"
            );
        }
        Err(_) => {
            tracing::warn!(
                user_id = %update.user_id,
                timeout_ms = HR_RECEIVED_PUBLISH_TIMEOUT.as_millis(),
                "Dropped hr.received publish after timeout (best-effort, next sample will refresh live state)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(bpm: i32, recorded_at: i64) -> HeartRateSample {
        HeartRateSample { bpm, recorded_at }
    }

    #[test]
    fn newest_of_empty_batch_is_none() {
        assert_eq!(newest_sample(&[]), None);
    }

    #[test]
    fn newest_is_greatest_recorded_at_regardless_of_order() {
        let batch = [s(60, 100), s(90, 300), s(70, 200)];
        assert_eq!(newest_sample(&batch), Some(s(90, 300)));
    }

    #[test]
    fn newest_tie_prefers_the_later_entry() {
        let batch = [s(60, 300), s(61, 300), s(50, 100)];
        assert_eq!(newest_sample(&batch), Some(s(61, 300)));
    }

    // --- record_live: cache is best-effort, the live publish is not -------

    use crate::redis_keys::LATEST_BPM_TTL_SECS;
    use std::sync::Mutex;

    const NOW: i64 = 1_700_000_000;

    /// How the fake `latest_bpm` store answers.
    enum Reply {
        Written,
        Newer,
        Fail,
        Hang,
    }

    struct FakeCache {
        reply: Reply,
        calls: usize,
    }

    impl FakeCache {
        fn new(reply: Reply) -> Self {
            Self { reply, calls: 0 }
        }
    }

    impl LatestCache for FakeCache {
        async fn compare_and_set(
            &mut self,
            _update: &HeartRateReceived,
            _ttl_secs: u64,
        ) -> Result<bool, redis::RedisError> {
            self.calls += 1;
            match self.reply {
                Reply::Written => Ok(true),
                Reply::Newer => Ok(false),
                Reply::Fail => Err(redis::RedisError::from(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    "redis down",
                ))),
                Reply::Hang => std::future::pending().await,
            }
        }
    }

    #[derive(Default)]
    struct FakeNats(Mutex<Vec<HeartRateReceived>>);

    impl FakeNats {
        fn published(&self) -> Vec<HeartRateReceived> {
            self.0.lock().unwrap().clone()
        }
    }

    impl LivePublisher for FakeNats {
        async fn publish_hr_received(&self, update: &HeartRateReceived) {
            self.0.lock().unwrap().push(update.clone());
        }
    }

    fn expected(sample: HeartRateSample) -> HeartRateReceived {
        HeartRateReceived {
            user_id: "u1".into(),
            bpm: sample.bpm,
            recorded_at: sample.recorded_at,
            received_at: NOW,
        }
    }

    async fn run(reply: Reply, sample: HeartRateSample) -> (LatestOutcome, usize, FakeNats) {
        let nats = FakeNats::default();
        let mut cache = FakeCache::new(reply);
        let out = record_live(&nats, &mut cache, "u1", sample, NOW).await;
        (out, cache.calls, nats)
    }

    #[tokio::test]
    async fn written_publishes() {
        let sample = s(72, NOW - 1);
        let (out, calls, nats) = run(Reply::Written, sample).await;
        assert_eq!(out, LatestOutcome::Updated);
        assert_eq!(calls, 1);
        assert_eq!(nats.published(), [expected(sample)]);
    }

    #[tokio::test]
    async fn redis_error_still_publishes() {
        let sample = s(72, NOW - 1);
        let (out, calls, nats) = run(Reply::Fail, sample).await;
        assert_eq!(out, LatestOutcome::Degraded);
        assert_eq!(calls, 1);
        assert_eq!(nats.published(), [expected(sample)]);
    }

    #[tokio::test(start_paused = true)]
    async fn redis_timeout_still_publishes_within_the_bound() {
        let sample = s(72, NOW - 1);
        let started = tokio::time::Instant::now();
        let (out, calls, nats) = run(Reply::Hang, sample).await;
        assert_eq!(out, LatestOutcome::Degraded);
        assert_eq!(calls, 1);
        assert_eq!(nats.published(), [expected(sample)]);
        assert_eq!(started.elapsed(), LATEST_BPM_REDIS_TIMEOUT);
    }

    #[tokio::test]
    async fn superseded_does_not_publish() {
        let (out, calls, nats) = run(Reply::Newer, s(72, NOW - 1)).await;
        assert_eq!(out, LatestOutcome::Superseded);
        assert_eq!(calls, 1);
        assert!(nats.published().is_empty());
    }

    #[tokio::test]
    async fn stale_touches_neither_redis_nor_nats() {
        let stale = s(72, NOW - LATEST_BPM_TTL_SECS as i64);
        // Whatever Redis would have said — including failing — is never asked.
        for reply in [Reply::Written, Reply::Fail, Reply::Hang] {
            let (out, calls, nats) = run(reply, stale).await;
            assert_eq!(out, LatestOutcome::Stale);
            assert_eq!(calls, 0, "a stale sample must not reach Redis");
            assert!(nats.published().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn update_latest_reports_timeout() {
        let mut cache = FakeCache::new(Reply::Hang);
        let err = update_latest(&mut cache, "u1", s(72, NOW), NOW)
            .await
            .unwrap_err();
        assert!(matches!(err, LatestCacheError::Timeout));
        assert_eq!(err.as_label(), "timeout");
    }
}
