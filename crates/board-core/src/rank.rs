//! Fractional ranks: the order of tasks within a column (ARCHITECTURE §3).
//!
//! A rank is a base-62 string (`0-9A-Za-z`, which is also ASCII order) that
//! sorts bytewise. It has an *integer part* — a head character that encodes
//! its own length (`a`..`z`: 1..26 digits for non-negative values, `Z`..`A`:
//! 1..26 digits for negative ones) followed by that many digits — and an
//! optional *fraction* with no trailing `0`. Appending after the last task
//! or prepending before the first increments or decrements the integer part,
//! so repeated appends grow the key logarithmically; inserting between two
//! neighbours takes the midpoint of their fractions. Moving a task therefore
//! writes one row and never renumbers a column.
//!
//! The algorithm is the well-known "fractional indexing" scheme, implemented
//! here from its description.

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;

const DIGITS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const BASE: u8 = 62;
/// The smallest integer part: `A` followed by 26 zeros. A rank may not be
/// exactly this (there would be nothing below it).
const SMALLEST_INTEGER_LEN: usize = 27;

/// A validated rank.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rank(String);

/// Why a rank could not be produced.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RankError {
    /// The lower bound is not below the upper bound.
    #[error("rank bounds out of order")]
    OutOfOrder,
    /// The integer space is exhausted (practically unreachable).
    #[error("rank space exhausted")]
    Exhausted,
}

fn digit_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'Z' => Some(c - b'A' + 10),
        b'a'..=b'z' => Some(c - b'a' + 36),
        _ => None,
    }
}

fn digit_char(v: u8) -> u8 {
    DIGITS[usize::from(v)]
}

/// Length of the integer part (head included) for a head character.
fn integer_len(head: u8) -> Option<usize> {
    match head {
        b'a'..=b'z' => Some(usize::from(head - b'a') + 2),
        b'A'..=b'Z' => Some(usize::from(b'Z' - head) + 2),
        _ => None,
    }
}

fn split(rank: &str) -> (&str, &str) {
    let len = rank
        .as_bytes()
        .first()
        .and_then(|&h| integer_len(h))
        .unwrap_or(rank.len())
        .min(rank.len());
    rank.split_at(len)
}

fn is_smallest_integer(int: &str) -> bool {
    int.len() == SMALLEST_INTEGER_LEN
        && int.as_bytes().first() == Some(&b'A')
        && int.bytes().skip(1).all(|b| b == b'0')
}

impl Rank {
    /// Parses and validates a rank.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let bad = |why: &str| CoreError::invalid("rank", why.to_owned());
        let bytes = raw.as_bytes();
        let head = *bytes.first().ok_or_else(|| bad("must not be empty"))?;
        let len = integer_len(head).ok_or_else(|| bad("bad head character"))?;
        if bytes.len() < len {
            return Err(bad("integer part too short"));
        }
        if !bytes.iter().all(|&b| digit_value(b).is_some()) {
            return Err(bad("must be base-62 digits"));
        }
        let (int, frac) = raw.split_at(len);
        if is_smallest_integer(int) && frac.is_empty() {
            return Err(bad("the smallest integer is reserved"));
        }
        if frac.ends_with('0') {
            return Err(bad("fraction must not end with 0"));
        }
        Ok(Self(raw.to_owned()))
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Length in bytes. The store re-spaces a column when a new rank would
    /// exceed [`crate::limits::MAX_RANK_LEN`].
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Always false: a rank is never empty.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// The rank of the first task in an empty column.
    pub fn first() -> Self {
        Self("a0".to_owned())
    }

    /// A rank strictly between `before` and `after` (either may be absent:
    /// the start or end of the column).
    pub fn between(before: Option<&Rank>, after: Option<&Rank>) -> Result<Self, RankError> {
        key_between(before.map(Rank::as_str), after.map(Rank::as_str)).map(Self)
    }

    /// `n` evenly spaced, increasing ranks for a column being re-spaced
    /// (short keys: consecutive integers from `a0`).
    pub fn spaced(n: usize) -> Result<Vec<Self>, RankError> {
        let mut out = Vec::with_capacity(n);
        let mut cur = "a0".to_owned();
        for _ in 0..n {
            out.push(Self(cur.clone()));
            cur = increment_integer(&cur).ok_or(RankError::Exhausted)?;
        }
        Ok(out)
    }
}

impl fmt::Display for Rank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Rank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Rank({})", self.0)
    }
}

impl Serialize for Rank {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Rank {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// The midpoint of two fractions `a < b` (`b` = `None` means 1). Neither has
/// a trailing `0`; the result has none either.
fn midpoint(a: &[u8], b: Option<&[u8]>) -> Vec<u8> {
    if let Some(b) = b {
        // Skip the common prefix (treating a missing digit of `a` as 0).
        let mut n = 0;
        while n < b.len() && a.get(n).copied().unwrap_or(b'0') == b[n] {
            n += 1;
        }
        if n > 0 {
            let mut out = b[..n].to_vec();
            out.extend(midpoint(a.get(n..).unwrap_or(&[]), Some(&b[n..])));
            return out;
        }
    }
    let da = a.first().and_then(|&c| digit_value(c)).unwrap_or(0);
    let db = b
        .and_then(|b| b.first())
        .and_then(|&c| digit_value(c))
        .unwrap_or(BASE);
    if db - da > 1 {
        // Round half up, as the reference algorithm does.
        let mid = (u16::from(da) + u16::from(db)).div_ceil(2);
        vec![digit_char(u8::try_from(mid).unwrap_or(BASE - 1))]
    } else if let Some(b) = b.filter(|b| b.len() > 1) {
        // b = d.xyz with a = (d-1)...: `d` alone is strictly between.
        vec![b[0]]
    } else {
        let mut out = vec![digit_char(da)];
        out.extend(midpoint(a.get(1..).unwrap_or(&[]), None));
        out
    }
}

fn increment_integer(int: &str) -> Option<String> {
    let bytes = int.as_bytes();
    let head = *bytes.first()?;
    let mut digits: Vec<u8> = bytes.get(1..)?.to_vec();
    let mut carry = true;
    for d in digits.iter_mut().rev() {
        let v = digit_value(*d)? + 1;
        if v == BASE {
            *d = b'0';
        } else {
            *d = digit_char(v);
            carry = false;
            break;
        }
    }
    if carry {
        if head == b'Z' {
            return Some("a0".to_owned());
        }
        if head == b'z' {
            return None;
        }
        let next = head + 1;
        if next > b'a' {
            digits.push(b'0');
        } else {
            digits.pop();
        }
        let mut out = vec![next];
        out.extend(digits);
        return String::from_utf8(out).ok();
    }
    let mut out = vec![head];
    out.extend(digits);
    String::from_utf8(out).ok()
}

fn decrement_integer(int: &str) -> Option<String> {
    let bytes = int.as_bytes();
    let head = *bytes.first()?;
    let mut digits: Vec<u8> = bytes.get(1..)?.to_vec();
    let mut borrow = true;
    for d in digits.iter_mut().rev() {
        let v = digit_value(*d)?;
        if v == 0 {
            *d = digit_char(BASE - 1);
        } else {
            *d = digit_char(v - 1);
            borrow = false;
            break;
        }
    }
    if borrow {
        if head == b'a' {
            return Some("Zz".to_owned());
        }
        if head == b'A' {
            return None;
        }
        let next = head - 1;
        if next < b'Z' {
            digits.push(digit_char(BASE - 1));
        } else {
            digits.pop();
        }
        let mut out = vec![next];
        out.extend(digits);
        return String::from_utf8(out).ok();
    }
    let mut out = vec![head];
    out.extend(digits);
    String::from_utf8(out).ok()
}

fn key_between(a: Option<&str>, b: Option<&str>) -> Result<String, RankError> {
    if let (Some(a), Some(b)) = (a, b)
        && a.cmp(b) != Ordering::Less
    {
        return Err(RankError::OutOfOrder);
    }
    let to_string = |v: Vec<u8>| String::from_utf8(v).map_err(|_| RankError::Exhausted);
    match (a, b) {
        (None, None) => Ok("a0".to_owned()),
        (None, Some(b)) => {
            let (ib, fb) = split(b);
            if is_smallest_integer(ib) {
                let mut out = ib.as_bytes().to_vec();
                out.extend(midpoint(&[], Some(fb.as_bytes())));
                return to_string(out);
            }
            if ib.len() < b.len() {
                return Ok(ib.to_owned());
            }
            decrement_integer(ib).ok_or(RankError::Exhausted)
        }
        (Some(a), None) => {
            let (ia, fa) = split(a);
            if let Some(i) = increment_integer(ia) {
                return Ok(i);
            }
            let mut out = ia.as_bytes().to_vec();
            out.extend(midpoint(fa.as_bytes(), None));
            to_string(out)
        }
        (Some(a), Some(b)) => {
            let (ia, fa) = split(a);
            let (ib, fb) = split(b);
            if ia == ib {
                let mut out = ia.as_bytes().to_vec();
                out.extend(midpoint(fa.as_bytes(), Some(fb.as_bytes())));
                return to_string(out);
            }
            let i = increment_integer(ia).ok_or(RankError::Exhausted)?;
            if i.as_str() < b {
                return Ok(i);
            }
            let mut out = ia.as_bytes().to_vec();
            out.extend(midpoint(fa.as_bytes(), None));
            to_string(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn r(s: &str) -> Rank {
        Rank::parse(s).unwrap()
    }

    #[test]
    fn known_values() {
        assert_eq!(Rank::between(None, None).unwrap().as_str(), "a0");
        assert_eq!(Rank::between(Some(&r("a0")), None).unwrap().as_str(), "a1");
        assert_eq!(Rank::between(None, Some(&r("a0"))).unwrap().as_str(), "Zz");
        assert_eq!(
            Rank::between(Some(&r("a0")), Some(&r("a1")))
                .unwrap()
                .as_str(),
            "a0V"
        );
        assert_eq!(Rank::between(Some(&r("az")), None).unwrap().as_str(), "b00");
        assert_eq!(Rank::between(None, Some(&r("Zz"))).unwrap().as_str(), "Zy");
    }

    #[test]
    fn rejects_bad_bounds_and_ranks() {
        assert_eq!(
            Rank::between(Some(&r("a1")), Some(&r("a0"))),
            Err(RankError::OutOfOrder)
        );
        assert!(Rank::parse("").is_err());
        assert!(Rank::parse("a").is_err());
        assert!(Rank::parse("a00").is_err());
        assert!(Rank::parse("a0!").is_err());
        assert!(Rank::parse(&format!("A{}", "0".repeat(26))).is_err());
    }

    #[test]
    fn appends_grow_logarithmically() {
        let mut last = Rank::first();
        for _ in 0..10_000 {
            let next = Rank::between(Some(&last), None).unwrap();
            assert!(next > last);
            last = next;
        }
        assert!(last.len() <= 4, "{last:?}");
        let mut first = Rank::first();
        for _ in 0..10_000 {
            let next = Rank::between(None, Some(&first)).unwrap();
            assert!(next < first);
            first = next;
        }
        assert!(first.len() <= 4, "{first:?}");
    }

    #[test]
    fn spaced_ranks_increase() {
        let ranks = Rank::spaced(5_000).unwrap();
        assert!(ranks.windows(2).all(|w| w[0] < w[1]));
        assert!(ranks.iter().all(|r| Rank::parse(r.as_str()).is_ok()));
    }

    #[test]
    fn repeated_inserts_into_one_gap_grow_slowly() {
        let lo = r("a0");
        let mut hi = r("a1");
        for _ in 0..300 {
            let mid = Rank::between(Some(&lo), Some(&hi)).unwrap();
            assert!(lo < mid && mid < hi);
            hi = mid;
        }
        // Roughly one character per ~6 halvings.
        assert!(hi.len() < 64, "{}", hi.len());
    }

    proptest! {
        #[test]
        fn between_is_strictly_between(ops in proptest::collection::vec((any::<bool>(), any::<u8>()), 1..200)) {
            // Build a column by random inserts, checking order at every step.
            let mut column: Vec<Rank> = vec![Rank::first()];
            for (_, pick) in ops {
                let i = usize::from(pick) % (column.len() + 1);
                let before = i.checked_sub(1).map(|j| &column[j]);
                let after = column.get(i);
                let new = Rank::between(before, after).unwrap();
                if let Some(b) = before { prop_assert!(*b < new); }
                if let Some(a) = after { prop_assert!(new < *a); }
                prop_assert!(Rank::parse(new.as_str()).is_ok());
                column.insert(i, new);
            }
            prop_assert!(column.windows(2).all(|w| w[0] < w[1]));
        }
    }
}
