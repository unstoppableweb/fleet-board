//! The orders of `query_items`. On the wire an
//! order is one word: the key, with `_desc` for the descending direction
//! (`updated`, `updated_desc`). `rank` and `unified` have one direction.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The direction of an order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Smallest first.
    #[default]
    Asc,
    /// Largest first.
    Desc,
}

/// How `query_items` orders cards. Every order breaks ties by item id, in
/// the order's direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueryOrder {
    /// One board only: status position, then rank (the board's columns, top
    /// to bottom). Manual rank exists only within one status column.
    Rank,
    /// The unified column's order (`get_unified_column`): priority (urgent
    /// first, unknown last), then board slug and id, then status position
    /// and id, then rank.
    Unified,
    /// Priority over none < low < medium < high < urgent.
    Priority(Direction),
    /// Creation time.
    Created(Direction),
    /// Last change time.
    Updated(Direction),
    /// Last status change time.
    StatusChanged(Direction),
    /// Title, ASCII letters compared without case, then bytewise.
    Title(Direction),
    /// Completion time. Items that are not complete come last in both
    /// directions.
    Completed(Direction),
    /// The estimate in points. Items with no estimate come last in
    /// both directions.
    Estimate(Direction),
    /// The due date. Items with no due date come last in both
    /// directions.
    Due(Direction),
    /// When the wait started (`waiting_since`). The filter
    /// must have a `waiting:` condition with agents
    /// ([`QueryOrder::needs_waiting_on`]), so every card has a wait.
    Waiting(Direction),
}

impl QueryOrder {
    /// Whether the order needs a single board (`rank`).
    pub fn needs_one_board(self) -> bool {
        self == Self::Rank
    }

    /// Whether the order needs a `waiting:` condition with agents
    /// (`waiting`). The page then reads only those agents'
    /// waits, through their index, as `rank` reads only one board.
    pub fn needs_waiting_on(self) -> bool {
        matches!(self, Self::Waiting(_))
    }

    /// The key name and direction, for the keyed orders.
    fn parts(self) -> (&'static str, Option<Direction>) {
        match self {
            Self::Rank => ("rank", None),
            Self::Unified => ("unified", None),
            Self::Priority(d) => ("priority", Some(d)),
            Self::Created(d) => ("created", Some(d)),
            Self::Updated(d) => ("updated", Some(d)),
            Self::StatusChanged(d) => ("status_changed", Some(d)),
            Self::Title(d) => ("title", Some(d)),
            Self::Completed(d) => ("completed", Some(d)),
            Self::Estimate(d) => ("estimate", Some(d)),
            Self::Due(d) => ("due", Some(d)),
            Self::Waiting(d) => ("waiting", Some(d)),
        }
    }
}

impl fmt::Display for QueryOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.parts() {
            (name, Some(Direction::Desc)) => write!(f, "{name}_desc"),
            (name, _) => f.write_str(name),
        }
    }
}

/// An order name that is not one of [`QueryOrder`]'s.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "unknown order \"{0}\": use rank, unified, priority, estimate, due, waiting, created, updated, status_changed, title or completed, with _desc for descending"
)]
pub struct UnknownOrder(pub String);

impl FromStr for QueryOrder {
    type Err = UnknownOrder;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (name, direction) = match text.strip_suffix("_desc") {
            Some(name) => (name, Direction::Desc),
            None => (text, Direction::Asc),
        };
        let keyed = |make: fn(Direction) -> Self| Ok(make(direction));
        match (name, direction) {
            ("rank", Direction::Asc) => Ok(Self::Rank),
            ("unified", Direction::Asc) => Ok(Self::Unified),
            ("priority", _) => keyed(Self::Priority),
            ("created", _) => keyed(Self::Created),
            ("updated", _) => keyed(Self::Updated),
            ("status_changed", _) => keyed(Self::StatusChanged),
            ("title", _) => keyed(Self::Title),
            ("completed", _) => keyed(Self::Completed),
            ("estimate", _) => keyed(Self::Estimate),
            ("due", _) => keyed(Self::Due),
            ("waiting", _) => keyed(Self::Waiting),
            _ => Err(UnknownOrder(text.to_owned())),
        }
    }
}

impl Serialize for QueryOrder {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for QueryOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}
