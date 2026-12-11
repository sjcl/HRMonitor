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
    #[should_panic(expected = "X must be a positive integer")]
    fn rejects_garbage() {
        parse_positive("X", "ten");
    }
}
