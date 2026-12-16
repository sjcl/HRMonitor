//! Small helpers for reading optional numeric settings from the environment.

/// Reads `name` as a positive integer, or returns `default` when it is unset.
///
/// A value that is set but unusable is a deployment mistake, so it panics at
/// startup rather than silently becoming the default.
pub fn positive_u32_or(name: &str, default: u32) -> u32 {
    match std::env::var(name) {
        Ok(raw) => parse_positive(name, &raw),
        Err(_) => default,
    }
}

/// Reads `name` as a positive integer no larger than `max`, or returns
/// `default` when it is unset. Zero, negatives, garbage and values that do
/// not fit (`> max`, or past `u64`) panic at startup, naming the variable.
pub fn positive_u64_or(name: &str, default: u64, max: u64) -> u64 {
    match std::env::var(name) {
        Ok(raw) => parse_positive_u64(name, &raw, max),
        Err(_) => default,
    }
}

fn parse_positive_u64(name: &str, raw: &str, max: u64) -> u64 {
    match raw.trim().parse::<u64>() {
        Ok(n) if n > 0 && n <= max => n,
        Ok(n) if n > max => panic!("{name} must be at most {max}, got {raw:?}"),
        _ => panic!("{name} must be a positive integer, got {raw:?}"),
    }
}

fn parse_positive(name: &str, raw: &str) -> u32 {
    match raw.trim().parse::<u32>() {
        Ok(n) if n > 0 => n,
        _ => panic!("{name} must be a positive integer, got {raw:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_positive_values() {
        assert_eq!(parse_positive("X", "7"), 7);
        assert_eq!(parse_positive("X", " 12 "), 12);
    }

    #[test]
    #[should_panic(expected = "X must be a positive integer")]
    fn rejects_zero() {
        parse_positive("X", "0");
    }

    #[test]
    fn parses_u64_within_bounds() {
        assert_eq!(parse_positive_u64("X", "1073741824", u64::MAX), 1 << 30);
        assert_eq!(parse_positive_u64("X", "5", 5), 5);
    }

    #[test]
    #[should_panic(expected = "X must be at most 5")]
    fn rejects_u64_above_max() {
        parse_positive_u64("X", "6", 5);
    }

    #[test]
    #[should_panic(expected = "X must be a positive integer")]
    fn rejects_u64_overflow_and_negative() {
        parse_positive_u64("X", "18446744073709551616", u64::MAX);
    }

    #[test]
    #[should_panic(expected = "X must be a positive integer")]
    fn rejects_u64_negative() {
        parse_positive_u64("X", "-1", u64::MAX);
    }

    #[test]
    #[should_panic(expected = "X must be a positive integer")]
    fn rejects_garbage() {
        parse_positive("X", "ten");
    }
}
