//! `hrmonitor history-dlq`: inspect and re-inject dead letters.
//!
//! ```text
//! hrmonitor history-dlq list [LIMIT]     show dead letters (headers only, no row values)
//! hrmonitor history-dlq replay SEQ...    re-publish row dead letters to hr.history.v1,
//!                                        then delete them from the DLQ
//! ```
//!
//! Re-injection is safe at any time: a row dead letter is a `HistoryBatch`
//! whose rows keep their original `received_at_us`, so the upsert can neither
//! duplicate them nor roll newer data back. Only `Hrm-Dlq-Format:
//! hr.history.v1` letters can be replayed; `raw` ones (unparseable messages)
//! must be inspected by hand. Fix the cause first (e.g. a migration), or the
//! rows come straight back.

use async_nats::jetstream::{self, message::PublishMessage};
use common::history::{HistoryNames, decode};

use crate::dlq::{
    FORMAT_BATCH, H_BATCH_ID, H_CLASS, H_DELIVERED, H_FAILED_AT, H_FORMAT, H_ORIG_SEQ, H_REASON,
    H_SQLSTATE,
};

pub const USAGE: &str = "\
usage: hrmonitor history-dlq list [LIMIT]
       hrmonitor history-dlq replay SEQ [SEQ...]
";

/// Entry point. Returns a process exit code.
pub async fn main(args: &[String]) -> u8 {
    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());
    let client = match async_nats::ConnectOptions::new()
        .name("hrmonitor-history-dlq")
        .connect(&nats_url)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot connect to NATS at {nats_url}: {e}");
            return 1;
        }
    };
    let js = jetstream::new(client);
    let names = HistoryNames::production();
    match args.first().map(String::as_str) {
        Some("list") => {
            let limit = match args.get(1).map(|s| s.parse::<usize>()) {
                None => 50,
                Some(Ok(n)) if n > 0 => n,
                _ => {
                    eprint!("{USAGE}");
                    return 2;
                }
            };
            match list(&js, &names, limit).await {
                Ok(lines) => {
                    for l in lines {
                        println!("{l}");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        Some("replay") if args.len() > 1 => {
            let mut code = 0;
            for raw in &args[1..] {
                let Ok(seq) = raw.parse::<u64>() else {
                    eprintln!("not a sequence number: {raw}");
                    code = 2;
                    continue;
                };
                match replay(&js, &names, seq).await {
                    Ok(rows) => println!("replayed DLQ seq {seq} ({rows} rows)"),
                    Err(e) => {
                        eprintln!("DLQ seq {seq}: {e}");
                        code = 1;
                    }
                }
            }
            code
        }
        _ => {
            eprint!("{USAGE}");
            2
        }
    }
}

/// One line per dead letter, oldest first: sequence, class, reason, SQLSTATE,
/// original sequence, batch id, deliveries, failure time, format, size.
pub async fn list(
    js: &jetstream::Context,
    names: &HistoryNames,
    limit: usize,
) -> Result<Vec<String>, String> {
    let mut stream = js
        .get_stream(&names.dlq_stream)
        .await
        .map_err(|e| format!("DLQ stream: {e}"))?;
    let state = stream
        .info()
        .await
        .map_err(|e| e.to_string())?
        .state
        .clone();
    let mut out = vec![format!(
        "{} dead letters, {} bytes (seq {}..={})",
        state.messages, state.bytes, state.first_sequence, state.last_sequence
    )];
    if state.messages == 0 {
        return Ok(out);
    }
    let mut seq = state.first_sequence;
    while seq <= state.last_sequence && out.len() <= limit {
        if let Ok(m) = stream.get_raw_message(seq).await {
            let h = |k: &str| {
                m.headers
                    .get(k)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".into())
            };
            out.push(format!(
                "seq={seq} class={} reason={} sqlstate={} orig_seq={} batch_id={} delivered={} failed_at={} format={} bytes={}",
                h(H_CLASS),
                h(H_REASON),
                h(H_SQLSTATE),
                h(H_ORIG_SEQ),
                h(H_BATCH_ID),
                h(H_DELIVERED),
                h(H_FAILED_AT),
                h(H_FORMAT),
                m.payload.len()
            ));
        }
        seq += 1;
    }
    Ok(out)
}

/// Re-publish one row dead letter to the history subject, wait for the ack,
/// then delete it from the DLQ. Returns the number of rows.
pub async fn replay(
    js: &jetstream::Context,
    names: &HistoryNames,
    seq: u64,
) -> Result<usize, String> {
    let stream = js
        .get_stream(&names.dlq_stream)
        .await
        .map_err(|e| format!("DLQ stream: {e}"))?;
    let m = stream
        .get_raw_message(seq)
        .await
        .map_err(|e| format!("get: {e}"))?;
    let format = m.headers.get(H_FORMAT).map(|v| v.to_string());
    if format.as_deref() != Some(FORMAT_BATCH) {
        return Err(format!(
            "format is {:?}, only {FORMAT_BATCH} dead letters can be replayed",
            format.unwrap_or_default()
        ));
    }
    let batch = decode(&m.payload).map_err(|e| format!("payload: {e}"))?;
    let rows = batch.rows.len();
    // A fresh Nats-Msg-Id: the original batch id may still be inside the
    // duplicate window of a recent attempt.
    let publish = PublishMessage::build()
        .payload(m.payload.clone())
        .message_id(format!("replay:{}:{seq}", names.dlq_stream));
    js.send_publish(names.subject.clone(), publish)
        .await
        .map_err(|e| format!("publish: {e}"))?
        .await
        .map_err(|e| format!("publish ack: {e}"))?;
    stream
        .delete_message(seq)
        .await
        .map_err(|e| format!("replayed, but could not delete from the DLQ: {e}"))?;
    Ok(rows)
}
