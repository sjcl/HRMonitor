//! The durable history path: Pulsoid workers → NATS JetStream → history-writer
//! → TimescaleDB.
//!
//! This module holds what the publisher (pulsoid-ingest) and the consumer
//! (`hrmonitor history-writer`) must agree on:
//!
//! * **Names** — stream `HR_HISTORY` on subject `hr.history.v1`, the durable
//!   pull consumer `history-writer`, and the dead-letter stream
//!   `HR_HISTORY_DLQ` on `hr.history.dlq.v1` ([`HistoryNames`]). Tests use a
//!   prefixed copy so they never touch the production stream.
//! * **Message format** — [`HistoryBatch`]: up to [`MAX_ROWS_PER_MESSAGE`]
//!   [`HistoryRow`]s as JSON, at most [`MAX_MESSAGE_BYTES`]. The `v1` in the
//!   subject is the format version; an incompatible change gets a new subject
//!   (and consumer) so old and new messages are never confused. The batch id
//!   is the `Nats-Msg-Id`, so a re-published batch is dropped by JetStream's
//!   duplicate window, and anything older is a no-op in the database (rows
//!   carry their `received_at_us`; see `common::ingest`).
//! * **Stream / consumer configuration and its limits** — [`StreamSettings`]
//!   from the environment, validated at startup, and [`ensure_stream`] /
//!   [`ensure_consumer`], which create what is missing, never delete or
//!   re-create anything, and report (without changing) a stream whose
//!   configuration differs from what this build expects.
//!
//! The live path (`hr.received.<user_id>` over core NATS) is not here and does
//! not depend on anything here: JetStream being down, full or misconfigured
//! affects history only.

use std::time::Duration;

use async_nats::jetstream::{self, consumer, stream};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::ingest::HistoryRow;

/// Production stream name.
pub const STREAM: &str = "HR_HISTORY";
/// Production subject; `v1` is the [`HistoryBatch`] format version.
pub const SUBJECT: &str = "hr.history.v1";
/// Production dead-letter stream.
pub const DLQ_STREAM: &str = "HR_HISTORY_DLQ";
pub const DLQ_SUBJECT: &str = "hr.history.dlq.v1";
/// The one durable pull consumer every history-writer instance shares.
pub const CONSUMER: &str = "history-writer";

/// Upper bound on rows in one message, enforced by the decoder. The publisher
/// sends at most `HistoryPublisherConfig::max_rows` (100) per message; the
/// headroom is for tools that re-inject DLQ entries. Also the most rows the
/// writer puts in one statement from a single message.
pub const MAX_ROWS_PER_MESSAGE: usize = 500;

/// Upper bound on one message's payload. Also the stream's
/// `max_message_size`, so an oversized publish is refused by JetStream instead
/// of being stored. 100 rows of JSON are ~12 KiB.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;

/// Defaults (see `.env.example`).
pub const DEFAULT_STREAM_MAX_BYTES: u64 = 1 << 30; // 1 GiB
pub const DEFAULT_STREAM_MAX_AGE_SECS: u64 = 86_400; // 24 h
pub const DEFAULT_DLQ_MAX_BYTES: u64 = 128 << 20; // 128 MiB
pub const DEFAULT_DLQ_MAX_AGE_SECS: u64 = 30 * 86_400; // 30 days
pub const DEFAULT_DUPLICATE_WINDOW_SECS: u64 = 120;

/// The largest `HISTORY_STREAM_MAX_AGE_SECS` this build supports. The
/// `heart_rate_1m` refresh window (48 h, migration
/// `20261216000000_minute_aggregate_refresh_48h.sql`) and the finalized-cache
/// boundary (`FINALIZED_AFTER_SECS`, 36 h) are sized for history that reaches
/// the database at most ~24 h after it was published. A longer retention
/// would let rows land in ranges already treated as final, so it is refused
/// at startup rather than silently allowed. (Rows that arrive later anyway —
/// a publisher that could not reach JetStream for a day, a DLQ re-injection —
/// are handled explicitly by history-writer; see its docs.)
pub const MAX_SUPPORTED_STREAM_MAX_AGE_SECS: u64 = crate::ingest::HISTORY_MAX_DELAY_SECS as u64;

/// Smallest accepted stream size: room for a few hundred full messages.
pub const MIN_STREAM_MAX_BYTES: u64 = 1 << 20;

/// `bpm` range a stored row may have: the union of what the HTTP ingest and
/// Pulsoid accept (both 20..=250 today).
pub const MIN_BPM: i32 = 20;
pub const MAX_BPM: i32 = 250;
/// How far in the future a `recorded_at` may be (clock skew of a client).
pub const MAX_FUTURE_SKEW_SECS: i64 = 86_400;
/// Longest accepted `user_id` (the `users.id` values are short opaque ids).
pub const MAX_USER_ID_LEN: usize = 128;

/// Stream, subject and consumer names. Production uses [`HistoryNames::production`];
/// integration tests use [`HistoryNames::prefixed`] so parallel runs and the
/// real stream never interfere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryNames {
    pub stream: String,
    pub subject: String,
    pub dlq_stream: String,
    pub dlq_subject: String,
    pub consumer: String,
}

impl HistoryNames {
    pub fn production() -> Self {
        Self {
            stream: STREAM.into(),
            subject: SUBJECT.into(),
            dlq_stream: DLQ_STREAM.into(),
            dlq_subject: DLQ_SUBJECT.into(),
            consumer: CONSUMER.into(),
        }
    }

    /// Isolated names for tests: `prefix` must be a valid stream-name token
    /// (letters, digits, `_`, `-`).
    pub fn prefixed(prefix: &str) -> Self {
        Self {
            stream: format!("{prefix}_HR_HISTORY"),
            subject: format!("{prefix}.hr.history.v1"),
            dlq_stream: format!("{prefix}_HR_HISTORY_DLQ"),
            dlq_subject: format!("{prefix}.hr.history.dlq.v1"),
            consumer: format!("{prefix}-history-writer"),
        }
    }
}

impl Default for HistoryNames {
    fn default() -> Self {
        Self::production()
    }
}

/// One `hr.history.v1` message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryBatch {
    /// Fixed when the batch is sealed and reused for every re-send of it;
    /// sent as `Nats-Msg-Id`.
    pub batch_id: Uuid,
    pub rows: Vec<HistoryRow>,
}

impl HistoryBatch {
    pub fn new(rows: Vec<HistoryRow>) -> Self {
        Self {
            batch_id: Uuid::new_v4(),
            rows,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("HistoryBatch always serializes")
    }
}

/// Why a message could not be turned into rows. Every variant is permanent:
/// re-delivering the same bytes cannot fix it, so the writer dead-letters the
/// message instead of retrying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    TooLarge { bytes: usize },
    Json(String),
    Empty,
    TooManyRows { rows: usize },
}

impl DecodeError {
    /// Fixed metric label.
    pub fn as_label(&self) -> &'static str {
        match self {
            DecodeError::TooLarge { .. } => "too_large",
            DecodeError::Json(_) => "invalid_json",
            DecodeError::Empty => "empty",
            DecodeError::TooManyRows { .. } => "too_many_rows",
        }
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::TooLarge { bytes } => {
                write!(f, "message is {bytes} bytes (max {MAX_MESSAGE_BYTES})")
            }
            // serde_json's message names positions and types, never values.
            DecodeError::Json(e) => write!(f, "not a HistoryBatch: {e}"),
            DecodeError::Empty => write!(f, "batch has no rows"),
            DecodeError::TooManyRows { rows } => {
                write!(f, "batch has {rows} rows (max {MAX_ROWS_PER_MESSAGE})")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// Parse and bound-check one message. Rows are not validated here; see
/// [`validate_row`].
pub fn decode(payload: &[u8]) -> Result<HistoryBatch, DecodeError> {
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(DecodeError::TooLarge {
            bytes: payload.len(),
        });
    }
    let batch: HistoryBatch =
        serde_json::from_slice(payload).map_err(|e| DecodeError::Json(e.to_string()))?;
    if batch.rows.is_empty() {
        return Err(DecodeError::Empty);
    }
    if batch.rows.len() > MAX_ROWS_PER_MESSAGE {
        return Err(DecodeError::TooManyRows {
            rows: batch.rows.len(),
        });
    }
    Ok(batch)
}

/// Whether a row could ever be stored. `Err` is a fixed reason string (no
/// values), used as a metric label and in DLQ headers.
pub fn validate_row(row: &HistoryRow, now_secs: i64) -> Result<(), &'static str> {
    if row.user_id.is_empty() || row.user_id.len() > MAX_USER_ID_LEN {
        return Err("invalid_user_id");
    }
    if row.user_id.chars().any(char::is_control) {
        return Err("invalid_user_id");
    }
    if !(MIN_BPM..=MAX_BPM).contains(&row.bpm) {
        return Err("bpm_out_of_range");
    }
    if row.recorded_at <= 0 || row.recorded_at > now_secs.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return Err("recorded_at_out_of_range");
    }
    // Microseconds, so it must be about 1e6 times a plausible second value.
    // A value in seconds (a unit mix-up) is caught here: it reads as 1970.
    let floor_us = 1_000_000_000i64 * crate::time::MICROS_PER_SEC; // 2001-09-09
    let ceil_us = now_secs
        .saturating_add(MAX_FUTURE_SKEW_SECS)
        .saturating_mul(crate::time::MICROS_PER_SEC);
    if row.received_at_us < floor_us || row.received_at_us > ceil_us {
        return Err("received_at_out_of_range");
    }
    Ok(())
}

/// Stream limits, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSettings {
    pub max_bytes: u64,
    pub max_age: Duration,
    pub dlq_max_bytes: u64,
    pub dlq_max_age: Duration,
    pub duplicate_window: Duration,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_STREAM_MAX_BYTES,
            max_age: Duration::from_secs(DEFAULT_STREAM_MAX_AGE_SECS),
            dlq_max_bytes: DEFAULT_DLQ_MAX_BYTES,
            dlq_max_age: Duration::from_secs(DEFAULT_DLQ_MAX_AGE_SECS),
            duplicate_window: Duration::from_secs(DEFAULT_DUPLICATE_WINDOW_SECS),
        }
    }
}

impl StreamSettings {
    /// `HISTORY_STREAM_MAX_BYTES`, `HISTORY_STREAM_MAX_AGE_SECS`,
    /// `HISTORY_DLQ_MAX_BYTES`, `HISTORY_DLQ_MAX_AGE_SECS`,
    /// `HISTORY_DUPLICATE_WINDOW_SECS`. Unset = default. Zero, negative,
    /// non-numeric, overflowing or unsupported values panic at startup (a
    /// deployment mistake, like the other settings). Logged once.
    pub fn from_env() -> Self {
        use crate::env::positive_u64_or;
        // i64::MAX: JetStream's max_bytes is an i64.
        let max_bytes = positive_u64_or(
            "HISTORY_STREAM_MAX_BYTES",
            DEFAULT_STREAM_MAX_BYTES,
            i64::MAX as u64,
        );
        let max_age_secs = positive_u64_or(
            "HISTORY_STREAM_MAX_AGE_SECS",
            DEFAULT_STREAM_MAX_AGE_SECS,
            MAX_SUPPORTED_STREAM_MAX_AGE_SECS,
        );
        let dlq_max_bytes = positive_u64_or(
            "HISTORY_DLQ_MAX_BYTES",
            DEFAULT_DLQ_MAX_BYTES,
            i64::MAX as u64,
        );
        // 10 years: far beyond any sensible value, but keeps Duration math safe.
        let dlq_max_age_secs = positive_u64_or(
            "HISTORY_DLQ_MAX_AGE_SECS",
            DEFAULT_DLQ_MAX_AGE_SECS,
            3650 * 86_400,
        );
        let dup_secs = positive_u64_or(
            "HISTORY_DUPLICATE_WINDOW_SECS",
            DEFAULT_DUPLICATE_WINDOW_SECS,
            3600,
        );
        let settings = Self {
            max_bytes,
            max_age: Duration::from_secs(max_age_secs),
            dlq_max_bytes,
            dlq_max_age: Duration::from_secs(dlq_max_age_secs),
            duplicate_window: Duration::from_secs(dup_secs),
        };
        if let Err(e) = settings.validate() {
            panic!("{e}");
        }
        tracing::info!(
            stream_max_bytes = settings.max_bytes,
            stream_max_age_secs = max_age_secs,
            dlq_max_bytes = settings.dlq_max_bytes,
            dlq_max_age_secs,
            duplicate_window_secs = dup_secs,
            "History stream settings"
        );
        settings
    }

    /// Cross-field checks.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_bytes < MIN_STREAM_MAX_BYTES {
            return Err(format!(
                "HISTORY_STREAM_MAX_BYTES must be at least {MIN_STREAM_MAX_BYTES}"
            ));
        }
        if self.dlq_max_bytes < MIN_STREAM_MAX_BYTES {
            return Err(format!(
                "HISTORY_DLQ_MAX_BYTES must be at least {MIN_STREAM_MAX_BYTES}"
            ));
        }
        if self.max_age.as_secs() > MAX_SUPPORTED_STREAM_MAX_AGE_SECS {
            return Err(format!(
                "HISTORY_STREAM_MAX_AGE_SECS must be at most {MAX_SUPPORTED_STREAM_MAX_AGE_SECS} \
                 (the heart_rate_1m refresh window and the finalized-cache boundary assume it)"
            ));
        }
        // JetStream requires the duplicate window to fit in max_age.
        if self.duplicate_window > self.max_age {
            return Err(
                "HISTORY_DUPLICATE_WINDOW_SECS must not exceed HISTORY_STREAM_MAX_AGE_SECS".into(),
            );
        }
        Ok(())
    }
}

/// The work-queue stream: one message is one batch, removed once a writer
/// acks it. `DiscardNew`: when full, new publishes are refused (the publisher
/// sees it and retries); stored, unprocessed history is never evicted to make
/// room. `max_age` is still a hard limit on how long an unprocessed message is
/// kept (measured from when JetStream stored it, not from `recorded_at`).
pub fn stream_config(names: &HistoryNames, s: &StreamSettings) -> stream::Config {
    stream::Config {
        name: names.stream.clone(),
        subjects: vec![names.subject.clone()],
        retention: stream::RetentionPolicy::WorkQueue,
        storage: stream::StorageType::File,
        discard: stream::DiscardPolicy::New,
        num_replicas: 1,
        max_bytes: s.max_bytes as i64,
        max_age: s.max_age,
        max_message_size: MAX_MESSAGE_BYTES as i32,
        duplicate_window: s.duplicate_window,
        description: Some("Heart-rate history awaiting history-writer (hr.history.v1)".into()),
        ..Default::default()
    }
}

/// The dead-letter stream: plain limits retention, also `DiscardNew` so a full
/// DLQ refuses (and the writer keeps the original un-acked) instead of
/// evicting older dead letters.
pub fn dlq_config(names: &HistoryNames, s: &StreamSettings) -> stream::Config {
    stream::Config {
        name: names.dlq_stream.clone(),
        subjects: vec![names.dlq_subject.clone()],
        retention: stream::RetentionPolicy::Limits,
        storage: stream::StorageType::File,
        discard: stream::DiscardPolicy::New,
        num_replicas: 1,
        max_bytes: s.dlq_max_bytes as i64,
        max_age: s.dlq_max_age,
        // Dead letters carry the original payload plus headers.
        max_message_size: (MAX_MESSAGE_BYTES + 16 * 1024) as i32,
        duplicate_window: s.duplicate_window,
        description: Some("hr.history.v1 messages or rows history-writer could not store".into()),
        ..Default::default()
    }
}

/// Ack deadline per delivery. A flush that runs longer sends progress
/// (`+WPI`) so the message is not re-delivered under a slow statement.
pub const ACK_WAIT: Duration = Duration::from_secs(30);
/// Messages delivered but not yet acked, across all writers.
pub const MAX_ACK_PENDING: i64 = 128;

/// The shared durable pull consumer. `max_deliver = -1`: never give up on a
/// message because of transient failures; permanent failures go to the DLQ.
pub fn consumer_config(names: &HistoryNames) -> consumer::pull::Config {
    consumer::pull::Config {
        durable_name: Some(names.consumer.clone()),
        filter_subject: names.subject.clone(),
        ack_policy: consumer::AckPolicy::Explicit,
        ack_wait: ACK_WAIT,
        max_deliver: -1,
        max_ack_pending: MAX_ACK_PENDING,
        deliver_policy: consumer::DeliverPolicy::All,
        description: Some("history-writer: hr.history.v1 → heart_rate_records".into()),
        ..Default::default()
    }
}

/// How much a configuration difference of an existing stream / consumer
/// matters. Existing objects are never deleted or re-created automatically;
/// the severity decides whether they may be used as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// A limit or timing differs (`max_bytes`, `ack_wait`, ...): reported, and
    /// the object is used as it is.
    Warn,
    /// The difference breaks a durability assumption of the history path
    /// (memory storage, `DiscardOld`, another retention, a finite
    /// `max_deliver`, ...): the history path does not use the object until an
    /// operator fixes it, and resumes on its own once fixed.
    Fatal,
}

/// One configuration difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub field: &'static str,
    pub severity: Severity,
    pub detail: String,
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.detail)
    }
}

/// True if any difference is [`Severity::Fatal`].
pub fn has_fatal(mismatches: &[Mismatch]) -> bool {
    mismatches.iter().any(|m| m.severity == Severity::Fatal)
}

/// Which of the two streams is being compared (they differ in what is fatal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    History,
    DeadLetter,
}

impl StreamKind {
    /// Of a stream configuration built by [`stream_config`] / [`dlq_config`].
    pub fn of(config: &stream::Config) -> Self {
        match config.retention {
            stream::RetentionPolicy::WorkQueue => StreamKind::History,
            _ => StreamKind::DeadLetter,
        }
    }

    /// Label for metrics and logs.
    pub fn label(self) -> &'static str {
        match self {
            StreamKind::History => "stream",
            StreamKind::DeadLetter => "dlq",
        }
    }
}

/// Differences between the stream we want and the one that exists.
/// Empty = identical in everything that matters.
///
/// | field | severity |
/// |---|---|
/// | `subjects`, `retention`, `storage` (Memory loses everything on restart), `discard` (Old evicts unwritten history) | Fatal |
/// | `max_age` of `HR_HISTORY` outside `1 s ..= 24 h` (0 = unlimited) | Fatal: the 48 h aggregate window and 36 h cache boundary assume it |
/// | `max_age` otherwise, `max_bytes`, `num_replicas`, `max_message_size`, `duplicate_window` | Warn |
pub fn stream_mismatches(want: &stream::Config, have: &stream::Config) -> Vec<Mismatch> {
    let kind = StreamKind::of(want);
    let mut out = Vec::new();
    macro_rules! cmp {
        ($field:ident, $severity:expr) => {
            if want.$field != have.$field {
                out.push(Mismatch {
                    field: stringify!($field),
                    severity: $severity,
                    detail: format!("want {:?}, have {:?}", want.$field, have.$field),
                });
            }
        };
    }
    cmp!(subjects, Severity::Fatal);
    cmp!(retention, Severity::Fatal);
    cmp!(storage, Severity::Fatal);
    cmp!(discard, Severity::Fatal);
    let age_supported = have.max_age > Duration::ZERO
        && have.max_age <= Duration::from_secs(MAX_SUPPORTED_STREAM_MAX_AGE_SECS);
    cmp!(
        max_age,
        if kind == StreamKind::History && !age_supported {
            Severity::Fatal
        } else {
            Severity::Warn
        }
    );
    cmp!(num_replicas, Severity::Warn);
    cmp!(max_bytes, Severity::Warn);
    cmp!(max_message_size, Severity::Warn);
    cmp!(duplicate_window, Severity::Warn);
    out
}

/// Same for the consumer.
///
/// | field | severity |
/// |---|---|
/// | `filter_subject`, `ack_policy` (anything but Explicit acks before the commit or never) | Fatal |
/// | `max_deliver` finite (> 0): messages would be dropped after N failures | Fatal |
/// | `ack_wait`, `max_ack_pending` | Warn |
pub fn consumer_mismatches(
    want: &consumer::pull::Config,
    have: &consumer::Config,
) -> Vec<Mismatch> {
    let mut out = Vec::new();
    let mut push = |field, severity, detail| {
        out.push(Mismatch {
            field,
            severity,
            detail,
        })
    };
    if want.filter_subject != have.filter_subject {
        push(
            "filter_subject",
            Severity::Fatal,
            format!(
                "want {:?}, have {:?}",
                want.filter_subject, have.filter_subject
            ),
        );
    }
    if want.ack_policy != have.ack_policy {
        push(
            "ack_policy",
            Severity::Fatal,
            format!("want {:?}, have {:?}", want.ack_policy, have.ack_policy),
        );
    }
    // 0 and -1 both mean unlimited.
    if have.max_deliver > 0 {
        push(
            "max_deliver",
            Severity::Fatal,
            format!("want unlimited (-1), have {}", have.max_deliver),
        );
    }
    if want.ack_wait != have.ack_wait {
        push(
            "ack_wait",
            Severity::Warn,
            format!("want {:?}, have {:?}", want.ack_wait, have.ack_wait),
        );
    }
    if want.max_ack_pending != have.max_ack_pending {
        push(
            "max_ack_pending",
            Severity::Warn,
            format!(
                "want {}, have {}",
                want.max_ack_pending, have.max_ack_pending
            ),
        );
    }
    out
}

/// Why setting up a stream or consumer failed.
#[derive(Debug)]
pub enum EnsureError {
    /// Worth retrying: no answer, connection down, server busy.
    Transient(String),
    /// Retrying will not help until an operator acts: JetStream disabled,
    /// account limits, an invalid configuration.
    Misconfigured(String),
}

impl std::fmt::Display for EnsureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnsureError::Transient(e) => write!(f, "transient: {e}"),
            EnsureError::Misconfigured(e) => write!(f, "misconfigured: {e}"),
        }
    }
}

impl std::error::Error for EnsureError {}

/// JetStream API error codes that no retry can fix.
fn is_config_error(code: u64) -> bool {
    use jetstream::ErrorCode as C;
    let c = jetstream::ErrorCode(code);
    c == C::JETSTREAM_NOT_ENABLED
        || c == C::JETSTREAM_NOT_ENABLED_FOR_ACCOUNT
        || c == C::ACCOUNT_RESOURCES_EXCEEDED
        || c == C::STORAGE_RESOURCES_EXCEEDED
        || c == C::INSUFFICIENT_RESOURCES
        || c == C::STREAM_SUBJECT_OVERLAP
        || c == C::BAD_REQUEST
        || c == C::STREAM_LIMITS
        || c == C::NO_ACCOUNT
        || c == C::MAXIMUM_CONSUMERS_LIMIT
}

/// Map any error carrying a JetStream API error to [`EnsureError`].
fn classify_api_error<E>(what: &str, err: E, api: Option<&jetstream::Error>) -> EnsureError
where
    E: std::fmt::Display,
{
    match api {
        Some(api) if is_config_error(api.error_code().0) => {
            EnsureError::Misconfigured(format!("{what}: {err}"))
        }
        _ => EnsureError::Transient(format!("{what}: {err}")),
    }
}

/// What [`ensure_stream`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamStatus {
    Created,
    /// Existed already. `mismatches` lists configuration differences; the
    /// stream is used as it is (never deleted or re-created to apply ours).
    Existing {
        mismatches: Vec<Mismatch>,
    },
}

/// Create `config`'s stream if it does not exist. Safe to run from many
/// processes at once: a lost creation race finds the winner's stream.
pub async fn ensure_stream(
    js: &jetstream::Context,
    config: &stream::Config,
) -> Result<StreamStatus, EnsureError> {
    use async_nats::jetstream::context::{CreateStreamErrorKind, GetStreamErrorKind};
    for _ in 0..3 {
        match js.get_stream(&config.name).await {
            Ok(mut stream) => {
                let info = stream
                    .info()
                    .await
                    .map_err(|e| EnsureError::Transient(format!("stream info: {e}")))?;
                return Ok(StreamStatus::Existing {
                    mismatches: stream_mismatches(config, &info.config),
                });
            }
            Err(e) => match e.kind() {
                GetStreamErrorKind::JetStream(api)
                    if api.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND => {}
                GetStreamErrorKind::JetStream(api) => {
                    let api = api.clone();
                    return Err(classify_api_error("get stream", e, Some(&api)));
                }
                _ => return Err(EnsureError::Transient(format!("get stream: {e}"))),
            },
        }
        match js.create_stream(config.clone()).await {
            Ok(_) => return Ok(StreamStatus::Created),
            Err(e) => match e.kind() {
                // Someone else created it (with a configuration other than
                // ours, or the server would have accepted ours): look again.
                CreateStreamErrorKind::JetStream(api)
                    if api.error_code() == jetstream::ErrorCode::STREAM_NAME_EXIST => {}
                CreateStreamErrorKind::JetStream(api) => {
                    let api = api.clone();
                    return Err(classify_api_error("create stream", e, Some(&api)));
                }
                CreateStreamErrorKind::JetStreamUnavailable => {
                    return Err(EnsureError::Misconfigured(format!("create stream: {e}")));
                }
                _ => return Err(EnsureError::Transient(format!("create stream: {e}"))),
            },
        }
    }
    Err(EnsureError::Transient(format!(
        "stream {} kept changing while being set up",
        config.name
    )))
}

/// Get or create the shared durable consumer, and report configuration
/// differences of an existing one (it is used as it is).
pub async fn ensure_consumer(
    js: &jetstream::Context,
    names: &HistoryNames,
) -> Result<(consumer::Consumer<consumer::pull::Config>, Vec<Mismatch>), EnsureError> {
    let stream = js
        .get_stream_no_info(&names.stream)
        .await
        .map_err(|e| EnsureError::Transient(format!("get stream: {e}")))?;
    let want = consumer_config(names);
    let mut consumer = stream
        .get_or_create_consumer(&names.consumer, want.clone())
        .await
        .map_err(|e| {
            let api = match e.kind() {
                async_nats::jetstream::stream::ConsumerErrorKind::JetStream(api) => {
                    Some(api.clone())
                }
                _ => None,
            };
            classify_api_error("get or create consumer", e, api.as_ref())
        })?;
    let info = consumer
        .info()
        .await
        .map_err(|e| EnsureError::Transient(format!("consumer info: {e}")))?;
    let mismatches = consumer_mismatches(&want, &info.config);
    Ok((consumer, mismatches))
}

/// Publish the configuration state of one object (`object` = `stream` /
/// `dlq` / `consumer`) as gauges, and log it when `log` is set (callers log
/// on the first check and when the state changes, not on every re-check).
/// Returns true if a difference is [`Severity::Fatal`].
///
/// * `pulsoid_history_config_mismatch{object}`: 1 if anything differs.
/// * `pulsoid_history_config_fatal{object}`: 1 if the object is not used.
pub fn report_mismatches(
    object: &'static str,
    name: &str,
    mismatches: &[Mismatch],
    log: bool,
) -> bool {
    let fatal = has_fatal(mismatches);
    metrics::gauge!("pulsoid_history_config_mismatch", "object" => object)
        .set(if mismatches.is_empty() { 0.0 } else { 1.0 });
    metrics::gauge!("pulsoid_history_config_fatal", "object" => object).set(if fatal {
        1.0
    } else {
        0.0
    });
    if log && !mismatches.is_empty() {
        let differences = mismatches
            .iter()
            .map(|m| m.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        if fatal {
            tracing::error!(
                object,
                name,
                differences = %differences,
                "Existing JetStream {object} breaks the history path's durability assumptions; \
                 the history path will NOT use it (it is never deleted or re-created \
                 automatically). Fix it with the NATS CLI; history resumes on its own once it \
                 matches. See docs/architecture.md"
            );
        } else {
            tracing::warn!(
                object,
                name,
                differences = %differences,
                "Existing JetStream {object} differs from this build's configuration in limits \
                 only; it is used as it is. Change it deliberately with the NATS CLI if needed"
            );
        }
    }
    fatal
}

/// Open a NATS connection of its own for the history path.
///
/// `async_nats::Client::clone` shares one TCP connection and one outbound
/// buffer, so history publishes waiting on JetStream would queue behind (or
/// in front of) the live `hr.received` traffic. A second `connect` gives the
/// history path its own socket and buffer. `retry_on_initial_connect`: the
/// call returns at once and the client keeps dialling in the background, so a
/// NATS outage at startup cannot stop the live path from starting.
pub async fn connect_dedicated(url: &str, name: &str) -> async_nats::Client {
    async_nats::ConnectOptions::new()
        .name(name)
        .retry_on_initial_connect()
        .connect(url)
        .await
        .expect("NATS URL is valid (connect with retry_on_initial_connect only fails on bad input)")
}

/// Exponential backoff with full-range jitter in `[d/2, d]`.
pub fn jittered(d: Duration) -> Duration {
    let half = d / 2;
    let span = d.saturating_sub(half).as_millis() as u64;
    if span == 0 {
        return d;
    }
    half + Duration::from_millis(rand::random_range(0..=span))
}

/// Next step of a 1s → 2s → … → `max` backoff.
pub fn next_backoff(current: Duration, max: Duration) -> Duration {
    (current * 2).min(max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> HistoryRow {
        HistoryRow {
            user_id: "u1".into(),
            recorded_at: 1_800_000_000,
            received_at_us: 1_800_000_000_123_456,
            bpm: 72,
        }
    }

    const NOW: i64 = 1_800_000_010;

    #[test]
    fn wire_format_is_stable() {
        let b = HistoryBatch {
            batch_id: Uuid::nil(),
            rows: vec![row()],
        };
        let json = String::from_utf8(b.encode()).unwrap();
        assert_eq!(
            json,
            r#"{"batch_id":"00000000-0000-0000-0000-000000000000","rows":[{"user_id":"u1","recorded_at":1800000000,"received_at_us":1800000000123456,"bpm":72}]}"#
        );
        assert_eq!(decode(json.as_bytes()).unwrap(), b);
    }

    #[test]
    fn decode_rejects_bad_messages() {
        assert!(matches!(decode(b"nope"), Err(DecodeError::Json(_))));
        assert!(matches!(
            decode(br#"{"batch_id":"00000000-0000-0000-0000-000000000000","rows":[]}"#),
            Err(DecodeError::Empty)
        ));
        let big = vec![b' '; MAX_MESSAGE_BYTES + 1];
        assert!(matches!(decode(&big), Err(DecodeError::TooLarge { .. })));
        let many = HistoryBatch::new(vec![row(); MAX_ROWS_PER_MESSAGE + 1]).encode();
        assert!(matches!(
            decode(&many),
            Err(DecodeError::TooManyRows { .. })
        ));
        // Missing field / wrong type.
        assert!(matches!(
            decode(
                br#"{"batch_id":"00000000-0000-0000-0000-000000000000","rows":[{"user_id":"u"}]}"#
            ),
            Err(DecodeError::Json(_))
        ));
    }

    #[test]
    fn json_error_text_carries_no_values() {
        let Err(DecodeError::Json(msg)) = decode(
            br#"{"batch_id":"00000000-0000-0000-0000-000000000000","rows":[{"user_id":"secret-user","recorded_at":"x","received_at_us":1,"bpm":1}]}"#,
        ) else {
            panic!()
        };
        assert!(!msg.contains("secret-user"), "{msg}");
    }

    #[test]
    fn rows_are_validated_with_units_checked() {
        assert_eq!(validate_row(&row(), NOW), Ok(()));
        let mut r = row();
        r.bpm = 19;
        assert_eq!(validate_row(&r, NOW), Err("bpm_out_of_range"));
        let mut r = row();
        r.user_id.clear();
        assert_eq!(validate_row(&r, NOW), Err("invalid_user_id"));
        let mut r = row();
        r.user_id = "a\nb".into();
        assert_eq!(validate_row(&r, NOW), Err("invalid_user_id"));
        // received_at in seconds instead of microseconds.
        let mut r = row();
        r.received_at_us = 1_800_000_000;
        assert_eq!(validate_row(&r, NOW), Err("received_at_out_of_range"));
        // recorded_at in milliseconds instead of seconds.
        let mut r = row();
        r.recorded_at = 1_800_000_000_000;
        assert_eq!(validate_row(&r, NOW), Err("recorded_at_out_of_range"));
    }

    #[test]
    fn settings_validation() {
        assert_eq!(StreamSettings::default().validate(), Ok(()));
        let s = StreamSettings {
            max_age: Duration::from_secs(MAX_SUPPORTED_STREAM_MAX_AGE_SECS + 1),
            ..Default::default()
        };
        assert!(s.validate().is_err());
        let s = StreamSettings {
            max_bytes: 1024,
            ..Default::default()
        };
        assert!(s.validate().is_err());
        let s = StreamSettings {
            max_age: Duration::from_secs(60),
            ..Default::default()
        };
        assert!(
            s.validate().is_err(),
            "duplicate window longer than max_age"
        );
    }

    #[test]
    fn stream_config_matches_the_design() {
        let c = stream_config(&HistoryNames::production(), &StreamSettings::default());
        assert_eq!(c.name, "HR_HISTORY");
        assert_eq!(c.subjects, vec!["hr.history.v1".to_string()]);
        assert_eq!(c.retention, stream::RetentionPolicy::WorkQueue);
        assert_eq!(c.storage, stream::StorageType::File);
        assert_eq!(c.discard, stream::DiscardPolicy::New);
        assert_eq!(c.num_replicas, 1);
        assert_eq!(c.max_bytes, 1 << 30);
        assert_eq!(c.max_age, Duration::from_secs(86_400));
        assert!(stream_mismatches(&c, &c).is_empty());
        let mut other = c.clone();
        other.discard = stream::DiscardPolicy::Old;
        other.max_bytes = 5;
        assert_eq!(stream_mismatches(&c, &other).len(), 2);
    }

    fn severity_of(m: &[Mismatch], field: &str) -> Option<Severity> {
        m.iter().find(|x| x.field == field).map(|x| x.severity)
    }

    #[test]
    fn stream_differences_that_break_durability_are_fatal() {
        let names = HistoryNames::production();
        let want = stream_config(&names, &StreamSettings::default());
        let check = |edit: &dyn Fn(&mut stream::Config), field: &str, sev: Severity| {
            let mut have = want.clone();
            edit(&mut have);
            let m = stream_mismatches(&want, &have);
            assert_eq!(severity_of(&m, field), Some(sev), "{field}: {m:?}");
            assert_eq!(has_fatal(&m), sev == Severity::Fatal);
        };
        check(
            &|h| h.storage = stream::StorageType::Memory,
            "storage",
            Severity::Fatal,
        );
        check(
            &|h| h.discard = stream::DiscardPolicy::Old,
            "discard",
            Severity::Fatal,
        );
        check(
            &|h| h.retention = stream::RetentionPolicy::Limits,
            "retention",
            Severity::Fatal,
        );
        check(
            &|h| h.subjects = vec!["other".into()],
            "subjects",
            Severity::Fatal,
        );
        check(&|h| h.max_age = Duration::ZERO, "max_age", Severity::Fatal);
        check(
            &|h| h.max_age = Duration::from_secs(MAX_SUPPORTED_STREAM_MAX_AGE_SECS + 1),
            "max_age",
            Severity::Fatal,
        );
        check(
            &|h| h.max_age = Duration::from_secs(3600),
            "max_age",
            Severity::Warn,
        );
        check(&|h| h.max_bytes = 2 << 30, "max_bytes", Severity::Warn);
        check(&|h| h.num_replicas = 3, "num_replicas", Severity::Warn);
        check(
            &|h| h.duplicate_window = Duration::from_secs(1),
            "duplicate_window",
            Severity::Warn,
        );

        // The DLQ keeps dead letters 30 days by design: its max_age is a limit.
        let dlq = dlq_config(&names, &StreamSettings::default());
        let mut have = dlq.clone();
        have.max_age = Duration::ZERO;
        assert_eq!(
            severity_of(&stream_mismatches(&dlq, &have), "max_age"),
            Some(Severity::Warn)
        );
        have.discard = stream::DiscardPolicy::Old;
        assert!(has_fatal(&stream_mismatches(&dlq, &have)));
    }

    #[test]
    fn consumer_differences_that_break_durability_are_fatal() {
        let want = consumer_config(&HistoryNames::production());
        let base = consumer::Config {
            durable_name: want.durable_name.clone(),
            filter_subject: want.filter_subject.clone(),
            ack_policy: want.ack_policy,
            ack_wait: want.ack_wait,
            max_deliver: want.max_deliver,
            max_ack_pending: want.max_ack_pending,
            ..Default::default()
        };
        assert!(consumer_mismatches(&want, &base).is_empty());
        let check = |edit: &dyn Fn(&mut consumer::Config), field: &str, sev: Option<Severity>| {
            let mut have = base.clone();
            edit(&mut have);
            assert_eq!(
                severity_of(&consumer_mismatches(&want, &have), field),
                sev,
                "{field}"
            );
        };
        check(
            &|h| h.ack_policy = consumer::AckPolicy::None,
            "ack_policy",
            Some(Severity::Fatal),
        );
        check(
            &|h| h.ack_policy = consumer::AckPolicy::All,
            "ack_policy",
            Some(Severity::Fatal),
        );
        check(
            &|h| h.filter_subject = "x".into(),
            "filter_subject",
            Some(Severity::Fatal),
        );
        check(&|h| h.max_deliver = 5, "max_deliver", Some(Severity::Fatal));
        check(&|h| h.max_deliver = 0, "max_deliver", None);
        check(
            &|h| h.ack_wait = Duration::from_secs(60),
            "ack_wait",
            Some(Severity::Warn),
        );
        check(
            &|h| h.max_ack_pending = 1000,
            "max_ack_pending",
            Some(Severity::Warn),
        );
    }

    #[test]
    fn consumer_config_matches_the_design() {
        let c = consumer_config(&HistoryNames::production());
        assert_eq!(c.durable_name.as_deref(), Some("history-writer"));
        assert_eq!(c.filter_subject, "hr.history.v1");
        assert_eq!(c.ack_policy, consumer::AckPolicy::Explicit);
        assert_eq!(c.ack_wait, Duration::from_secs(30));
        assert_eq!(c.max_deliver, -1);
        assert_eq!(c.max_ack_pending, 128);
    }

    #[test]
    fn prefixed_names_never_collide_with_production() {
        let p = HistoryNames::prefixed("T1");
        let prod = HistoryNames::production();
        assert_ne!(p.stream, prod.stream);
        assert_ne!(p.subject, prod.subject);
        assert_ne!(p.consumer, prod.consumer);
        assert!(!p.subject.starts_with("hr."));
    }

    #[test]
    fn jitter_stays_in_range() {
        for _ in 0..1000 {
            let j = jittered(Duration::from_secs(4));
            assert!(j >= Duration::from_secs(2) && j <= Duration::from_secs(4));
        }
        assert_eq!(
            next_backoff(Duration::from_secs(16), Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }
}
