//! The process ids that a signal may target.
//!
//! `kill(2)` and `killpg(2)` give a special meaning to some values: `0` is
//! the caller's own process group, `-1` is every process the caller may
//! signal, any other negative value is a whole process group, and `1` is
//! `init`/`launchd`. On 2026-11-16 a test elsewhere sent `kill(-1, SIGKILL)`
//! and stopped every process of the owner's user. So every signal site in
//! fleet-board takes a [`SignalPid`], which only holds a value greater than
//! 1 that fits the platform's `pid_t`: the check is in the type, and a site
//! cannot forget it. This module does no I/O; the sending is in the crates
//! that send (`board_daemon::signal`).
use std::fmt;

/// A process id greater than 1 that fits in an `i32` (`pid_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SignalPid(i32);

impl SignalPid {
    /// `raw` as a signal target, or `None` for `1`, `0`, any negative value
    /// and any value over `i32::MAX`.
    #[must_use]
    pub fn new(raw: i64) -> Option<Self> {
        i32::try_from(raw).ok().filter(|pid| *pid > 1).map(Self)
    }

    /// [`SignalPid::new`] for an unsigned id, as `Child::id` gives it.
    #[must_use]
    pub fn from_u32(raw: u32) -> Option<Self> {
        Self::new(i64::from(raw))
    }

    /// A decimal id as written in a pid file or `ps` output: only ASCII
    /// digits after trimming, no sign, no other text.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let digits = text.trim();
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        digits.parse::<i64>().ok().and_then(Self::new)
    }

    /// The id, always greater than 1.
    #[must_use]
    pub fn get(self) -> i32 {
        self.0
    }
}

impl fmt::Display for SignalPid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::SignalPid;

    #[test]
    fn special_and_out_of_range_values_are_refused() {
        for raw in [i64::MIN, -2, -1, 0, 1, i64::from(i32::MAX) + 1, i64::MAX] {
            assert_eq!(SignalPid::new(raw), None, "{raw}");
        }
        assert_eq!(SignalPid::from_u32(0), None);
        assert_eq!(SignalPid::from_u32(1), None);
        assert_eq!(
            SignalPid::from_u32(u32::MAX),
            None,
            "u32::MAX does not fit pid_t"
        );
    }

    #[test]
    fn ordinary_ids_are_kept() {
        assert_eq!(SignalPid::new(2).map(SignalPid::get), Some(2));
        assert_eq!(SignalPid::new(4242).map(SignalPid::get), Some(4242));
        assert_eq!(
            SignalPid::new(i64::from(i32::MAX)).map(SignalPid::get),
            Some(i32::MAX)
        );
        assert_eq!(SignalPid::from_u32(31337).map(SignalPid::get), Some(31337));
        assert_eq!(
            SignalPid::new(77).map(|pid| pid.to_string()),
            Some("77".to_owned())
        );
    }

    #[test]
    fn parse_takes_only_plain_decimal_ids_over_one() {
        for text in [
            "",
            " ",
            "0",
            "1",
            "-1",
            "+5",
            "-0",
            "12x",
            "x12",
            "1 2",
            "0x10",
            "99999999999",
            "\u{0663}",
        ] {
            assert_eq!(SignalPid::parse(text), None, "{text:?}");
        }
        assert_eq!(SignalPid::parse("42").map(SignalPid::get), Some(42));
        assert_eq!(SignalPid::parse(" 4242\n").map(SignalPid::get), Some(4242));
        assert_eq!(SignalPid::parse("0002").map(SignalPid::get), Some(2));
    }
}
