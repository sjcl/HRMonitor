//! Wall-clock helpers.
//!
//! Centralised so every backend crate shares a single "now in unix
//! seconds" implementation. Uses `std::time::SystemTime` directly
//! (no `chrono`) but handles the pre-epoch error case instead of
//! `.unwrap()` — the old inlined helpers panicked if the OS clock
//! was set before 1970 (e.g. an unsynced container clock at boot,
//! a BIOS RTC glitch).

use std::time::{SystemTime, UNIX_EPOCH};

/// Current **wall-clock** time as seconds since `UNIX_EPOCH`.
///
/// Note: this is wall-clock, not monotonic — it can jump backwards
/// on NTP adjustments and should not be used for measuring elapsed
/// durations. Use [`std::time::Instant`] for that.
///
/// Never panics. If the system clock is set before `UNIX_EPOCH` this
/// returns a negative value (the number of seconds the clock is
/// *before* 1970, negated) so that comparisons against DB-stored
/// expiries remain monotonic and existing rows simply look
/// not-expired until the clock is corrected.
pub fn unix_now_secs() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// Microseconds in one second.
pub const MICROS_PER_SEC: i64 = 1_000_000;

/// Current **wall-clock** time as microseconds since `UNIX_EPOCH`.
///
/// Used only for `heart_rate_records.received_at`, the arrival order of
/// history rows (see [`ReceiveClock`]). Every other timestamp in the system
/// stays in whole seconds. Like [`unix_now_secs`] it never panics: a pre-epoch
/// clock gives a negative value, and a clock past year ~294,000 saturates.
pub fn unix_now_micros() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_micros()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_micros()).map_or(i64::MIN, |us| -us),
    }
}

/// Whole seconds of a microsecond timestamp, rounded toward the past (so a
/// pre-epoch value is not rounded up to a later second).
pub fn micros_to_secs(us: i64) -> i64 {
    us.div_euclid(MICROS_PER_SEC)
}

/// Strictly increasing receive timestamps for one source of samples.
///
/// The wall clock can step backwards (NTP) or return the same microsecond
/// twice. A history row's `received_at` decides which of two readings of one
/// `(user_id, recorded_at)` survives (the later one), so readings of one user
/// handled by one worker must never tie or go backwards: each call returns
/// `max(now_us, previous + 1)`.
///
/// The guarantee is per clock instance (one Pulsoid worker = one user). It
/// says nothing across processes or hosts: there, `received_at` is only as
/// ordered as the clocks are synchronised, and a tie is resolved in favour of
/// the row already stored (see `common::ingest`).
#[derive(Debug, Default, Clone, Copy)]
pub struct ReceiveClock {
    last_us: Option<i64>,
}

impl ReceiveClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// The receive time for a sample arriving now.
    pub fn tick(&mut self) -> i64 {
        self.tick_at(unix_now_micros())
    }

    /// [`tick`](Self::tick) with an explicit wall-clock reading. Saturates at
    /// `i64::MAX` (a tie, ~292,000 years from now) instead of overflowing.
    pub fn tick_at(&mut self, now_us: i64) -> i64 {
        let us = match self.last_us {
            Some(last) => now_us.max(last.saturating_add(1)),
            None => now_us,
        };
        self.last_us = Some(us);
        us
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_micros_agrees_with_now_secs() {
        let us = unix_now_micros();
        let s = unix_now_secs();
        assert!((micros_to_secs(us) - s).abs() <= 1);
        assert!(us > 1_600_000_000 * MICROS_PER_SEC);
    }

    #[test]
    fn micros_to_secs_floors() {
        assert_eq!(micros_to_secs(1_999_999), 1);
        assert_eq!(micros_to_secs(2_000_000), 2);
        assert_eq!(micros_to_secs(-1), -1);
        assert_eq!(micros_to_secs(0), 0);
    }

    #[test]
    fn receive_clock_is_strictly_increasing() {
        let mut c = ReceiveClock::new();
        assert_eq!(c.tick_at(100), 100);
        // Same microsecond twice: bumped.
        assert_eq!(c.tick_at(100), 101);
        // Clock stepped backwards: still after the previous value.
        assert_eq!(c.tick_at(50), 102);
        // Clock moved forward past the bumped values: follows it again.
        assert_eq!(c.tick_at(1_000), 1_000);
    }

    #[test]
    fn receive_clock_saturates_instead_of_overflowing() {
        let mut c = ReceiveClock::new();
        assert_eq!(c.tick_at(i64::MAX), i64::MAX);
        assert_eq!(c.tick_at(0), i64::MAX);
    }

    #[test]
    fn real_clock_never_repeats() {
        let mut c = ReceiveClock::new();
        let mut prev = c.tick();
        for _ in 0..10_000 {
            let n = c.tick();
            assert!(n > prev);
            prev = n;
        }
    }
}
