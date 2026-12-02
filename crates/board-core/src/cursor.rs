//! Event sequence numbers and the self-verifying cursor
//! `<store_id>.<seq>.<tag>` (ARCHITECTURE §5).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;
use crate::id::StoreId;

/// The position of an event in the board's log: strictly increasing in
/// commit order, no gaps visible to readers, starting at 1. `0` means
/// "before the first event".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seq(pub u64);

impl Seq {
    /// Before the first event.
    pub const ZERO: Self = Self(0);
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A random 32-bit value stored on each event row when it is written. A
/// cursor carries the tag of the event it points at, so a log that was
/// rewound and reused the same `seq` is detected (ARCHITECTURE §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventTag(pub u32);

/// A resume point in the event log: `<store_id>.<seq>.<tag>`, opaque to
/// clients. `Cursor::start(store_id)` (`<store_id>.0.0`) means "from the
/// beginning".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cursor {
    /// The database the cursor belongs to.
    pub store_id: StoreId,
    /// The last event the holder has seen.
    pub seq: Seq,
    /// The tag of that event (`0` for [`Seq::ZERO`]).
    pub tag: EventTag,
}

impl Cursor {
    /// Before the first event of `board`.
    pub fn start(store_id: StoreId) -> Self {
        Self {
            store_id,
            seq: Seq::ZERO,
            tag: EventTag(0),
        }
    }

    /// Whether this is the "from the beginning" cursor.
    pub fn is_start(&self) -> bool {
        self.seq == Seq::ZERO
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{:08x}", self.store_id, self.seq.0, self.tag.0)
    }
}

impl FromStr for Cursor {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || CoreError::invalid("cursor", "expected <store_id>.<seq>.<tag>");
        let mut parts = s.split('.');
        let (Some(store), Some(seq), Some(tag), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        let store_id = store.parse::<StoreId>().map_err(|_| bad())?;
        let seq = seq.parse::<u64>().map_err(|_| bad())?;
        let tag = u32::from_str_radix(tag, 16).map_err(|_| bad())?;
        Ok(Self {
            store_id,
            seq: Seq(seq),
            tag: EventTag(tag),
        })
    }
}

impl Serialize for Cursor {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Cursor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let c = Cursor {
            store_id: StoreId::new(),
            seq: Seq(1042),
            tag: EventTag(0xdead_beef),
        };
        let s = c.to_string();
        assert!(s.ends_with(".1042.deadbeef"));
        assert_eq!(s.parse::<Cursor>().unwrap(), c);
    }

    #[test]
    fn start_cursor() {
        let b = StoreId::new();
        let c: Cursor = format!("{b}.0.0").parse().unwrap();
        assert!(c.is_start());
        assert_eq!(c, Cursor::start(b));
    }

    #[test]
    fn rejects_malformed() {
        assert!("".parse::<Cursor>().is_err());
        assert!("42".parse::<Cursor>().is_err());
        let b = StoreId::new();
        assert!(format!("{b}.x.0").parse::<Cursor>().is_err());
        assert!(format!("{b}.1.0.0").parse::<Cursor>().is_err());
    }
}
