//! How long an idle model stays loaded.

use std::time::{SystemTime, UNIX_EPOCH};

/// The meaning of a `keep_alive` value, as in Ollama's API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepAlive {
    /// Never unload: any negative value, or `infinite`.
    Forever,
    /// Unload after this many idle seconds; 0 is right after the request.
    Seconds(u64),
}

/// Used when the configured value cannot be read.
pub const DEFAULT: KeepAlive = KeepAlive::Seconds(300);

impl KeepAlive {
    /// `5m`, `1h30m`, `90` (seconds), `0`, `-1`, `infinite`. `None` if it is none of these.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_lowercase();
        if matches!(value.as_str(), "infinite" | "inf" | "never") {
            return Some(Self::Forever);
        }
        let (negative, duration) = match value.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, value.as_str()),
        };
        let seconds = seconds_of(duration)?;
        Some(if negative && seconds > 0 {
            Self::Forever
        } else {
            Self::Seconds(seconds)
        })
    }

    pub fn has_expired(self, idle_secs: u64) -> bool {
        match self {
            Self::Forever => false,
            // At least one second, so that a model is not unloaded between the
            // end of its load and the request that it was loaded for.
            Self::Seconds(limit) => idle_secs > limit,
        }
    }
}

fn seconds_of(duration: &str) -> Option<u64> {
    if let Ok(seconds) = duration.parse::<u64>() {
        return Some(seconds);
    }
    let mut total_ms: u64 = 0;
    let mut rest = duration;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        let number: u64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let unit = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        let unit_ms = match &rest[..unit] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        };
        total_ms = total_ms.checked_add(number.checked_mul(unit_ms)?)?;
        rest = &rest[unit..];
    }
    (!duration.is_empty()).then_some(total_ms.div_ceil(1_000))
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_read_as_seconds() {
        for (value, seconds) in [
            ("5m", 300),
            ("1h", 3_600),
            ("1h30m", 5_400),
            ("120s", 120),
            ("300", 300),
            ("1500ms", 2),
            ("0", 0),
            ("0s", 0),
            (" 10M ", 600),
        ] {
            assert_eq!(
                KeepAlive::parse(value),
                Some(KeepAlive::Seconds(seconds)),
                "{value}"
            );
        }
    }

    #[test]
    fn a_negative_value_keeps_the_model_loaded() {
        for value in ["-1", "-1m", "-5s", "infinite", "inf", "never"] {
            assert_eq!(KeepAlive::parse(value), Some(KeepAlive::Forever), "{value}");
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for value in [
            "",
            "-",
            "soon",
            "5x",
            "m",
            "1.5h",
            "5m30",
            "99999999999999999999h",
        ] {
            assert_eq!(KeepAlive::parse(value), None, "{value}");
        }
    }

    #[test]
    fn zero_expires_right_after_the_request_and_forever_never_does() {
        assert!(!KeepAlive::Seconds(0).has_expired(0));
        assert!(KeepAlive::Seconds(0).has_expired(1));
        assert!(!KeepAlive::Seconds(300).has_expired(300));
        assert!(KeepAlive::Seconds(300).has_expired(301));
        assert!(!KeepAlive::Forever.has_expired(u64::MAX));
    }
}
