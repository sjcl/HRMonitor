//! What a failed history write means for the messages that carried it.

/// Classification of a failed `insert_samples_multi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryWriteError {
    /// The database is unreachable, restarting, overloaded, or the statement
    /// lost a serialization / deadlock race. Delay-NAK and retry; nothing is
    /// wrong with the rows.
    Transient,
    /// The error *may* be caused by one row's data (SQLSTATE class 22 / 23).
    /// Not trusted on its own: the batch is split until single rows fail by
    /// themselves, and only those are dead-lettered.
    InvalidRow,
    /// The schema does not match this build (undefined table / column, type
    /// mismatch, missing privilege). Every row would fail: stop consuming
    /// (delay-NAK at the slowest rate) and alert. Nothing is dead-lettered.
    Systemic,
}

impl HistoryWriteError {
    /// Fixed metric label.
    pub fn as_label(self) -> &'static str {
        match self {
            HistoryWriteError::Transient => "transient",
            HistoryWriteError::InvalidRow => "invalid_row",
            HistoryWriteError::Systemic => "systemic",
        }
    }
}

/// SQLSTATE of a database error, if any.
pub fn sqlstate(e: &sqlx::Error) -> Option<String> {
    match e {
        sqlx::Error::Database(db) => db.code().map(|c| c.into_owned()),
        _ => None,
    }
}

/// Map a write error to what to do about it.
///
/// | error | class |
/// |---|---|
/// | I/O, TLS, pool timeout / closed, protocol | Transient |
/// | `08xxx` connection exception | Transient |
/// | `40001` serialization, `40P01` deadlock | Transient |
/// | `57P01`..`57P03` admin / crash shutdown, cannot connect now | Transient |
/// | `53xxx` insufficient resources (`53100` disk full, `53300` too many connections) | Transient (disk full is also logged as critical) |
/// | `55P03` lock not available, `57014` statement timeout / cancel | Transient |
/// | `22xxx` data exception, `23xxx` integrity violation | InvalidRow (isolated, not trusted per batch) |
/// | `42xxx` (undefined table / column, datatype mismatch, privilege) | Systemic |
/// | anything else | Transient (kept and retried, logged as unclassified) |
pub fn classify(e: &sqlx::Error) -> HistoryWriteError {
    use HistoryWriteError::*;
    match e {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Protocol(_)
        | sqlx::Error::WorkerCrashed => Transient,
        sqlx::Error::Database(_) => match sqlstate(e).as_deref() {
            Some(code) => classify_sqlstate(code),
            None => Transient,
        },
        _ => Transient,
    }
}

pub fn classify_sqlstate(code: &str) -> HistoryWriteError {
    use HistoryWriteError::*;
    let class = code.get(..2).unwrap_or("");
    match (class, code) {
        ("08", _) | ("53", _) | ("57", _) | (_, "40001") | (_, "40P01") | (_, "55P03") => Transient,
        ("22", _) | ("23", _) => InvalidRow,
        ("42", _) => Systemic,
        _ => Transient,
    }
}

/// Disk-full on the database server: retried like any transient error, but
/// worth a louder log line.
pub fn is_disk_full(e: &sqlx::Error) -> bool {
    sqlstate(e).as_deref() == Some("53100")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlstates_map_to_classes() {
        use HistoryWriteError::*;
        for c in [
            "08006", "08001", "40001", "40P01", "57P01", "57P03", "53300", "53100", "57014",
            "55P03",
        ] {
            assert_eq!(classify_sqlstate(c), Transient, "{c}");
        }
        for c in ["22003", "22P02", "23502", "23514"] {
            assert_eq!(classify_sqlstate(c), InvalidRow, "{c}");
        }
        for c in ["42P01", "42703", "42804", "42501"] {
            assert_eq!(classify_sqlstate(c), Systemic, "{c}");
        }
        // Unknown classes are kept and retried, never dead-lettered.
        assert_eq!(classify_sqlstate("XX000"), Transient);
        assert_eq!(classify_sqlstate(""), Transient);
    }

    #[test]
    fn non_database_errors_are_transient() {
        assert_eq!(
            classify(&sqlx::Error::PoolTimedOut),
            HistoryWriteError::Transient
        );
        assert_eq!(
            classify(&sqlx::Error::Io(std::io::Error::other("reset"))),
            HistoryWriteError::Transient
        );
    }
}
