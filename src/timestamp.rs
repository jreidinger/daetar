//! A point in time with nanosecond precision, as stored in tar and PAX headers.

use std::time::{Duration, SystemTime};

/// Seconds since the Unix epoch plus a nanosecond part in `0..1_000_000_000`.
/// Negative times are represented as GNU tar and the kernel do: `sec` is floored and `nsec`
/// counts forward from it (-1.5 s is `sec: -2, nsec: 500_000_000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamp {
    pub sec: i64,
    pub nsec: u32,
}

impl Timestamp {
    pub const fn from_secs(sec: i64) -> Self {
        Self { sec, nsec: 0 }
    }

    /// Parses a PAX time value: `[-]digits[.digits]`, e.g. `1700000000.123456789`.
    /// Digits beyond nanosecond precision are truncated. Returns `None` if malformed.
    pub fn parse_pax(value: &str) -> Option<Self> {
        let (negative, rest) = match value.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, value),
        };
        let (int, frac) = rest.split_once('.').unwrap_or((rest, ""));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if (int.is_empty() && frac.is_empty()) || !digits(int) || !digits(frac) {
            return None;
        }

        let secs: i64 = if int.is_empty() { 0 } else { int.parse().ok()? };
        let mut nsec = 0u32;
        for i in 0..9 {
            nsec = nsec * 10 + frac.as_bytes().get(i).map_or(0, |d| (d - b'0') as u32);
        }

        Some(match (negative, nsec) {
            (false, _) => Self { sec: secs, nsec },
            (true, 0) => Self {
                sec: -secs,
                nsec: 0,
            },
            (true, _) => Self {
                sec: -secs - 1,
                nsec: 1_000_000_000 - nsec,
            },
        })
    }

    pub fn to_system_time(self) -> SystemTime {
        if self.sec >= 0 {
            SystemTime::UNIX_EPOCH + Duration::new(self.sec as u64, self.nsec)
        } else {
            SystemTime::UNIX_EPOCH - Duration::from_secs(self.sec.unsigned_abs())
                + Duration::from_nanos(self.nsec as u64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(sec: i64, nsec: u32) -> Option<Timestamp> {
        Some(Timestamp { sec, nsec })
    }

    #[test]
    fn parses_pax_times() {
        assert_eq!(Timestamp::parse_pax("1700000000"), ts(1_700_000_000, 0));
        assert_eq!(
            Timestamp::parse_pax("1700000000.5"),
            ts(1_700_000_000, 500_000_000)
        );
        assert_eq!(
            Timestamp::parse_pax("1700000000.123456789"),
            ts(1_700_000_000, 123_456_789)
        );
        // Precision beyond nanoseconds is truncated, not rounded.
        assert_eq!(Timestamp::parse_pax("1.1234567899"), ts(1, 123_456_789));
        assert_eq!(Timestamp::parse_pax("0.000000001"), ts(0, 1));
        assert_eq!(Timestamp::parse_pax(".25"), ts(0, 250_000_000));
    }

    #[test]
    fn negative_times_are_floored() {
        assert_eq!(Timestamp::parse_pax("-1"), ts(-1, 0));
        assert_eq!(Timestamp::parse_pax("-1.5"), ts(-2, 500_000_000));
        assert_eq!(Timestamp::parse_pax("-0.25"), ts(-1, 750_000_000));
    }

    #[test]
    fn malformed_values_are_rejected() {
        for bad in [
            "",
            "-",
            ".",
            "abc",
            "1.2x",
            "1e9",
            " 1",
            "1.-2",
            "--1",
            "99999999999999999999",
        ] {
            assert_eq!(Timestamp::parse_pax(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn converts_to_system_time() {
        let t = Timestamp { sec: 10, nsec: 500 }.to_system_time();
        assert_eq!(
            t.duration_since(SystemTime::UNIX_EPOCH).unwrap(),
            Duration::new(10, 500)
        );
        // -1.5 s is 1.5 s before the epoch.
        let t = Timestamp {
            sec: -2,
            nsec: 500_000_000,
        }
        .to_system_time();
        assert_eq!(
            SystemTime::UNIX_EPOCH.duration_since(t).unwrap(),
            Duration::from_millis(1500)
        );
    }
}
