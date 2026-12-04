//! The result of the `stats` read (feature `stats`): day series of item
//! counts and activity, for the Statistics page.
//!
//! Every count uses the CURRENT board, project, owner and kind of an item.
//! A deleted item counts nowhere.

use serde::{Deserialize, Serialize};

use crate::{Cursor, DueDate, Timestamp};

/// One day of a [`Stats`] series, in the caller's offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsDay {
    /// The day.
    pub day: DueDate,
    /// Items created on this day.
    pub created: u64,
    /// Items whose current `completed_at` is on this day.
    pub completed: u64,
    /// Items created by the end of this day.
    pub scope: u64,
    /// Items whose current `completed_at` is by the end of this day.
    pub done: u64,
    /// `comment_added` events of this day.
    pub comments: u64,
    /// `item_moved` events of this day that changed the status.
    pub status_changes: u64,
}

/// Why the event counts of a [`Stats`] result are not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatsTruncation {
    /// The range holds more events than one read walks.
    EventCap,
}

/// The event counts stop before the end of the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsTruncated {
    /// Why.
    pub reason: StatsTruncation,
    /// The `at` of the last event that the read walked, in the order that
    /// the events were written. `comments` and `status_changes` for the
    /// events written after it are not counted. An event's `at` can be a
    /// little out of write order, so this is a close guide and not a strict
    /// time boundary.
    pub walked_until: Timestamp,
}

/// The result of `stats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    /// One entry for each day of the range, in day order.
    pub days: Vec<StatsDay>,
    /// Items waiting on an answer now.
    pub waits_open_now: u64,
    /// Present when the event counts are not complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<StatsTruncated>,
    /// The cursor the counts are consistent with.
    pub cursor: Cursor,
}
