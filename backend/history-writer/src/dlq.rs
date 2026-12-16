//! Dead letters: what history-writer could not store, kept for inspection and
//! re-injection in `HR_HISTORY_DLQ` (`hr.history.dlq.v1`).
//!
//! A dead letter's **body** is either
//!
//! * a [`HistoryBatch`] of the rows that failed (`Hrm-Dlq-Format:
//!   hr.history.v1`), with the original `batch_id` and the rows' original
//!   `received_at_us` — re-publishing it to `hr.history.v1` is safe at any
//!   time, because rows keep their version; or
//! * the original payload as received (`Hrm-Dlq-Format: raw`) when it could not
//!   be parsed at all. Not re-injectable as is.
//!
//! **Headers** carry what an operator needs and nothing else (no error text,
//! which could echo values): class, reason label, SQLSTATE, original stream
//! and sequence, batch id, delivery count, failure time.
//!
//! The original message is acked only after JetStream acked the dead letter;
//! if the dead letter cannot be stored, the original stays un-acked and is
//! retried. `Nats-Msg-Id` is derived from the original sequence, so a retry
//! within the duplicate window does not store the dead letter twice (after
//! it, a duplicate is possible and harmless).

use async_nats::HeaderMap;
use async_nats::jetstream::{self, message::PublishMessage};
use bytes::Bytes;
use common::history::{HistoryBatch, HistoryNames};
use std::time::Duration;

pub const H_CLASS: &str = "Hrm-Dlq-Class";
pub const H_REASON: &str = "Hrm-Dlq-Reason";
pub const H_SQLSTATE: &str = "Hrm-Dlq-Sqlstate";
pub const H_ORIG_STREAM: &str = "Hrm-Dlq-Orig-Stream";
pub const H_ORIG_SEQ: &str = "Hrm-Dlq-Orig-Seq";
pub const H_BATCH_ID: &str = "Hrm-Dlq-Batch-Id";
pub const H_DELIVERED: &str = "Hrm-Dlq-Delivered";
pub const H_FAILED_AT: &str = "Hrm-Dlq-Failed-At";
pub const H_FORMAT: &str = "Hrm-Dlq-Format";
pub const FORMAT_BATCH: &str = "hr.history.v1";
pub const FORMAT_RAW: &str = "raw";

/// Timeout for one dead-letter publish and its ack.
pub const DLQ_PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);

/// One dead letter to store.
#[derive(Debug, Clone)]
pub struct DeadLetter {
    /// `invalid_message` (whole message unusable) or `invalid_row`.
    pub class: &'static str,
    /// Fixed reason label (`invalid_json`, `bpm_out_of_range`, `db_22003`...).
    pub reason: String,
    pub sqlstate: Option<String>,
    pub orig_stream: String,
    pub orig_seq: u64,
    pub batch_id: Option<String>,
    pub delivered: i64,
    pub body: DeadLetterBody,
}

#[derive(Debug, Clone)]
pub enum DeadLetterBody {
    Rows(HistoryBatch),
    Raw(Bytes),
}

impl DeadLetter {
    fn msg_id(&self) -> String {
        let kind = match self.body {
            DeadLetterBody::Rows(_) => "rows",
            DeadLetterBody::Raw(_) => "raw",
        };
        format!("dlq:{}:{}:{kind}", self.orig_stream, self.orig_seq)
    }
}

/// Publish `letter` and wait for JetStream to ack it.
pub async fn publish(
    js: &jetstream::Context,
    names: &HistoryNames,
    letter: &DeadLetter,
) -> Result<(), String> {
    let mut headers = HeaderMap::new();
    headers.insert(H_CLASS, letter.class);
    headers.insert(H_REASON, letter.reason.as_str());
    if let Some(s) = &letter.sqlstate {
        headers.insert(H_SQLSTATE, s.as_str());
    }
    headers.insert(H_ORIG_STREAM, letter.orig_stream.as_str());
    headers.insert(H_ORIG_SEQ, letter.orig_seq.to_string().as_str());
    if let Some(id) = &letter.batch_id {
        headers.insert(H_BATCH_ID, id.as_str());
    }
    headers.insert(H_DELIVERED, letter.delivered.to_string().as_str());
    headers.insert(
        H_FAILED_AT,
        common::time::unix_now_secs().to_string().as_str(),
    );
    let (format, payload) = match &letter.body {
        DeadLetterBody::Rows(b) => (FORMAT_BATCH, Bytes::from(b.encode())),
        DeadLetterBody::Raw(raw) => (FORMAT_RAW, raw.clone()),
    };
    headers.insert(H_FORMAT, format);

    let publish = PublishMessage::build()
        .payload(payload)
        .headers(headers)
        .message_id(letter.msg_id());
    let send = async {
        let ack = js
            .send_publish(names.dlq_subject.clone(), publish)
            .await
            .map_err(|e| format!("dead-letter publish failed: {e}"))?;
        ack.await
            .map(|_| ())
            .map_err(|e| format!("dead-letter not acked: {e}"))
    };
    match tokio::time::timeout(DLQ_PUBLISH_TIMEOUT, send).await {
        Ok(r) => r,
        Err(_) => Err("dead-letter publish timed out".into()),
    }
}
