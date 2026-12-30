//! Shared task and project item types (ARCHITECTURE §3).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::agent::AgentRef;
use crate::board::BoardSlug;
use crate::error::CoreError;
use crate::id::{AgentId, BoardId, ProjectId, StatusId, TaskId, WaitId};
use crate::limits;
use crate::rank::Rank;
use crate::refs::PullRequestRef;
pub use crate::status::ItemKind;
use crate::text::{multi_line, single_line, validated_string};
use crate::time::Timestamp;

validated_string!(
    /// A non-empty waiting question in markdown, at most 16 KiB after trimming.
    WaitingQuestion
);

impl WaitingQuestion {
    /// Parses and trims a waiting question.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::invalid("question", "must not be empty"));
        }
        let value = multi_line("question", trimmed, limits::MAX_WAITING_QUESTION_BYTES)?;
        Ok(Self(value))
    }
}

/// Stable identity for either kind of item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ItemId {
    /// A task id with the tsk_ prefix.
    Task(TaskId),
    /// A project item id with the prj_ prefix.
    Project(ProjectId),
}

impl ItemId {
    /// The kind represented by this id.
    pub const fn kind(self) -> ItemKind {
        match self {
            Self::Task(_) => ItemKind::Task,
            Self::Project(_) => ItemKind::Project,
        }
    }

    /// Whether the string begins with either item-id prefix.
    pub fn looks_like(raw: &str) -> bool {
        TaskId::looks_like(raw) || ProjectId::looks_like(raw)
    }
}

impl From<TaskId> for ItemId {
    fn from(value: TaskId) -> Self {
        Self::Task(value)
    }
}

impl From<ProjectId> for ItemId {
    fn from(value: ProjectId) -> Self {
        Self::Project(value)
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Task(id) => fmt::Display::fmt(id, f),
            Self::Project(id) => fmt::Display::fmt(id, f),
        }
    }
}

impl FromStr for ItemId {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if TaskId::looks_like(raw) {
            raw.parse().map(Self::Task)
        } else if ProjectId::looks_like(raw) {
            raw.parse().map(Self::Project)
        } else {
            Err(CoreError::invalid("item", "expected a tsk_ or prj_ id"))
        }
    }
}

impl Serialize for ItemId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ItemId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

validated_string!(
    /// An item title: 1-300 characters on one line.
    ItemTitle
);

impl ItemTitle {
    /// Parses an item title.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        single_line("title", raw, limits::MAX_TITLE_LEN).map(Self)
    }
}

validated_string!(
    /// Markdown item description, up to 64 KiB.
    Description
);

impl Description {
    /// Parses an item description.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        multi_line("description", raw, limits::MAX_DESCRIPTION_BYTES).map(Self)
    }

    /// The empty description.
    pub fn empty() -> Self {
        Self(String::new())
    }

    /// Whether this description is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Default for Description {
    fn default() -> Self {
        Self::empty()
    }
}

validated_string!(
    /// A client-chosen key, unique across a board's tasks and projects.
    ItemKey
);

impl ItemKey {
    /// Parses a key containing 1-128 ASCII letters, digits, . _ : / or -.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let valid = !raw.is_empty()
            && raw.len() <= limits::MAX_KEY_LEN
            && raw.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'-')
            });
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CoreError::invalid(
                "key",
                "expected 1-128 characters of A-Z a-z 0-9 . _ : / -",
            ))
        }
    }
}

/// How urgent an item is. Unknown future values sort lowest.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    /// No priority set.
    #[default]
    None,
    /// Low priority.
    Low,
    /// Medium priority.
    Medium,
    /// High priority.
    High,
    /// Urgent priority.
    Urgent,
    /// A priority this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl PartialOrd for Priority {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Priority {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.level().cmp(&other.level())
    }
}

impl Priority {
    /// Every known priority in ascending order.
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Urgent,
    ];

    /// Wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Urgent => "urgent",
            Self::Unknown => "unknown",
        }
    }

    /// Stable integer ordering; unknown priorities sort lowest.
    pub const fn level(self) -> i64 {
        match self {
            Self::Unknown => -1,
            Self::None => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
            Self::Urgent => 4,
        }
    }

    /// Converts an integer ordering value to a priority.
    pub const fn from_level(level: i64) -> Self {
        match level {
            0 => Self::None,
            1 => Self::Low,
            2 => Self::Medium,
            3 => Self::High,
            4 => Self::Urgent,
            _ => Self::Unknown,
        }
    }

    /// Parses a known priority name.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|priority| priority.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| {
                CoreError::invalid(
                    "priority",
                    "expected one of none, low, medium, high, urgent",
                )
            })
    }
}

/// An item's estimate in points: a whole number from 0 to
/// [`Estimate::MAX`]. The number means the same on every board; a board's
/// [`crate::EstimateScale`] gives its label and decides which values a
/// write may set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Estimate(u8);

// The schema states the stored range (0 to 64), not the `u8` it wraps, so an
// MCP client sees the same limit the daemon enforces.
#[cfg(feature = "json-schema")]
impl schemars::JsonSchema for Estimate {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Estimate")
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "integer",
            "minimum": 0,
            "maximum": 64,
            "description": "An estimate in points, 0 to 64; the board's scale must accept a new value."
        })
    }
}

impl Estimate {
    /// The largest storable estimate (room for a later, larger scale).
    pub const MAX: u8 = 64;

    /// The estimate's points.
    pub fn points(self) -> u8 {
        self.0
    }

    /// Parses a number of points, 0 to [`Estimate::MAX`].
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        raw.trim()
            .parse::<u8>()
            .ok()
            .and_then(|points| Self::try_from(points).ok())
            .ok_or_else(|| CoreError::invalid("estimate", "expected a whole number from 0 to 64"))
    }
}

impl TryFrom<u8> for Estimate {
    type Error = CoreError;

    fn try_from(points: u8) -> Result<Self, CoreError> {
        if points <= Self::MAX {
            Ok(Self(points))
        } else {
            Err(CoreError::invalid(
                "estimate",
                "expected a whole number from 0 to 64",
            ))
        }
    }
}

impl From<Estimate> for u8 {
    fn from(estimate: Estimate) -> Self {
        estimate.0
    }
}

impl std::fmt::Display for Estimate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// An item's due date: a calendar date with no time and no time
/// zone, `YYYY-MM-DD`, from 1970-01-01 to 9999-12-31. Every reader sees the
/// same date; "overdue" and "due soon" compare it with the reader's own
/// local date ([`DueDate::mark`]). The derived order is the calendar order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DueDate {
    year: u16,
    month: u8,
    day: u8,
}

#[cfg(feature = "json-schema")]
impl schemars::JsonSchema for DueDate {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("DueDate")
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "format": "date",
            "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$",
            "description": "A due date, YYYY-MM-DD (1970-01-01 to 9999-12-31), with no time or time zone."
        })
    }
}

/// How a due date compares with the reader's local date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueMark {
    /// Before today.
    Overdue,
    /// From today to [`DueDate::SOON_DAYS`] days after it.
    Soon,
    /// Later.
    Later,
}

const DUE_EXPECTED: &str = "expected a date YYYY-MM-DD from 1970-01-01 to 9999-12-31";

/// Weekday names, Monday first (as [`DueDate::weekday`]).
const WEEKDAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

impl DueDate {
    /// The first storable year.
    pub const MIN_YEAR: u16 = 1970;
    /// The last storable year.
    pub const MAX_YEAR: u16 = 9999;
    /// A date up to this many days after today is "due soon".
    pub const SOON_DAYS: i64 = 7;

    /// Builds a date from its parts, checking the calendar.
    pub fn from_ymd(year: u16, month: u8, day: u8) -> Result<Self, CoreError> {
        let valid = (Self::MIN_YEAR..=Self::MAX_YEAR).contains(&year)
            && (1..=12).contains(&month)
            && day >= 1
            && day <= days_in_month(year, month);
        if valid {
            Ok(Self { year, month, day })
        } else {
            Err(CoreError::invalid("due", DUE_EXPECTED))
        }
    }

    /// Parses exactly `YYYY-MM-DD` (zero-padded, no time, no spaces).
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let bytes = raw.as_bytes();
        let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
        if bytes.len() != 10
            || bytes[4] != b'-'
            || bytes[7] != b'-'
            || !digits(0..4)
            || !digits(5..7)
            || !digits(8..10)
        {
            return Err(CoreError::invalid("due", DUE_EXPECTED));
        }
        let number = |range: std::ops::Range<usize>| {
            bytes[range]
                .iter()
                .fold(0_u16, |n, digit| n * 10 + u16::from(digit - b'0'))
        };
        let month =
            u8::try_from(number(5..7)).map_err(|_| CoreError::invalid("due", DUE_EXPECTED))?;
        let day =
            u8::try_from(number(8..10)).map_err(|_| CoreError::invalid("due", DUE_EXPECTED))?;
        Self::from_ymd(number(0..4), month, day)
    }

    /// The year.
    pub fn year(self) -> u16 {
        self.year
    }

    /// The month, 1 to 12.
    pub fn month(self) -> u8 {
        self.month
    }

    /// The day of the month, 1 to 31.
    pub fn day(self) -> u8 {
        self.day
    }

    /// Days since 1970-01-01 (the proleptic Gregorian calendar).
    pub fn days(self) -> i64 {
        // Howard Hinnant's `days_from_civil`.
        let (month, day) = (i64::from(self.month), i64::from(self.day));
        let year = i64::from(self.year) - i64::from(month <= 2);
        let era = year.div_euclid(400);
        let year_of_era = year - era * 400;
        let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    /// The date `days` days after 1970-01-01, if it is in range.
    pub fn from_days(days: i64) -> Result<Self, CoreError> {
        // Howard Hinnant's `civil_from_days`.
        let out_of_range = || CoreError::invalid("due", DUE_EXPECTED);
        let shifted = days.checked_add(719_468).ok_or_else(out_of_range)?;
        let era = shifted.div_euclid(146_097);
        let day_of_era = shifted - era * 146_097;
        let year_of_era =
            (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_index = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * month_index + 2) / 5 + 1;
        let month = if month_index < 10 {
            month_index + 3
        } else {
            month_index - 9
        };
        let year = year_of_era + era * 400 + i64::from(month <= 2);
        Self::from_ymd(
            u16::try_from(year).map_err(|_| out_of_range())?,
            u8::try_from(month).map_err(|_| out_of_range())?,
            u8::try_from(day).map_err(|_| out_of_range())?,
        )
    }

    /// The UTC date of a timestamp (the daemon's "today" when a caller sends
    /// none), clamped into the storable range.
    pub fn utc_date(at: crate::Timestamp) -> Self {
        let days = at.0.div_euclid(86_400_000);
        Self::from_days(days.clamp(0, 2_932_896)).unwrap_or(Self {
            year: Self::MIN_YEAR,
            month: 1,
            day: 1,
        })
    }

    /// The day of the week: 0 is Monday, 6 is Sunday.
    pub fn weekday(self) -> u8 {
        // 1970-01-01 was a Thursday (3).
        u8::try_from((self.days() + 3).rem_euclid(7)).unwrap_or(0)
    }

    /// The date `days` days later (or earlier, when negative).
    pub fn add_days(self, days: i64) -> Result<Self, CoreError> {
        let days = self
            .days()
            .checked_add(days)
            .ok_or_else(|| CoreError::invalid("due", DUE_EXPECTED))?;
        Self::from_days(days)
    }

    /// Reads a due date the way a person types it, relative to `today` (the
    /// caller's local date): `YYYY-MM-DD`, `today`, `tomorrow`, `+3d`,
    /// `+2w`, or a weekday (`fri`, `friday`: the next one, never today).
    pub fn parse_relative(raw: &str, today: Self) -> Result<Self, CoreError> {
        let text = raw.trim().to_ascii_lowercase();
        let relative_expected = || {
            CoreError::invalid(
                "due",
                "expected YYYY-MM-DD, today, tomorrow, +<n>d, +<n>w or a weekday",
            )
        };
        match text.as_str() {
            "today" => return Ok(today),
            "tomorrow" => return today.add_days(1),
            _ => {}
        }
        if let Some(count) = text.strip_prefix('+') {
            // `+<n>d` or `+<n>w`: ASCII digits only, so a non-ASCII unit or a
            // sign cannot reach the number, and a checked multiply keeps a
            // large count from wrapping (it is out of range instead).
            let (number, per_unit) = if let Some(number) = count.strip_suffix('d') {
                (number, 1)
            } else if let Some(number) = count.strip_suffix('w') {
                (number, 7)
            } else {
                return Err(relative_expected());
            };
            if number.is_empty() || !number.bytes().all(|digit| digit.is_ascii_digit()) {
                return Err(relative_expected());
            }
            let days = number
                .parse::<i64>()
                .ok()
                .and_then(|number| number.checked_mul(per_unit))
                .ok_or_else(|| CoreError::invalid("due", DUE_EXPECTED))?;
            return today.add_days(days);
        }
        if text.len() >= 3
            && let Some(target) = WEEKDAYS.iter().position(|name| name.starts_with(&text))
        {
            let target = i64::try_from(target).unwrap_or(0);
            let ahead = (target - i64::from(today.weekday())).rem_euclid(7);
            return today.add_days(if ahead == 0 { 7 } else { ahead });
        }
        if text.len() == 10 && text.as_bytes()[4] == b'-' {
            return Self::parse(&text);
        }
        Err(relative_expected())
    }

    /// How this date compares with `today`, the reader's local date. A
    /// reader shows no mark on a completed item (the caller checks that).
    pub fn mark(self, today: Self) -> DueMark {
        let ahead = self.days() - today.days();
        if ahead < 0 {
            DueMark::Overdue
        } else if ahead <= Self::SOON_DAYS {
            DueMark::Soon
        } else {
            DueMark::Later
        }
    }
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Reads a card's `due`: a valid `YYYY-MM-DD` date, or `None` for
/// anything else (absent, null, not a string, an invalid or out-of-range
/// date). A write still accepts only a valid date ([`DueDate::parse`]).
fn lenient_due<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<DueDate>, D::Error> {
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::String(raw)) => DueDate::parse(&raw).ok(),
            _ => None,
        },
    )
}

impl TryFrom<String> for DueDate {
    type Error = CoreError;

    fn try_from(raw: String) -> Result<Self, CoreError> {
        Self::parse(&raw)
    }
}

impl From<DueDate> for String {
    fn from(date: DueDate) -> Self {
        date.to_string()
    }
}

impl std::fmt::Display for DueDate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Which item notifications a subscriber receives.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionLevel {
    /// Comments, progress notes, status changes, ownership, and subscriptions.
    All,
    /// Status changes, ownership, dependency clears, and subscriptions.
    #[default]
    Status,
    /// Remain subscribed without receiving notifications.
    None,
    /// A level this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl SubscriptionLevel {
    /// Every level accepted from a request.
    pub const ALL: [Self; 3] = [Self::All, Self::Status, Self::None];

    /// Stable wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Status => "status",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a known subscription level.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|level| level.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| CoreError::invalid("level", "expected all, status or none"))
    }
}

/// How an item's creator is subscribed when it creates the item: the
/// `subscription.creator_level` setting and `create_item`'s `creator_level`.
///
/// Unlike [`SubscriptionLevel::None`], which is a subscription that receives
/// no notifications, [`CreatorLevel::None`] means the creator is not
/// subscribed at all.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreatorLevel {
    /// Subscribed at `all`: comments and progress notes too.
    #[default]
    All,
    /// Subscribed at `status`.
    Status,
    /// Not subscribed.
    None,
    /// A value this build does not know (refused in requests and settings).
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl CreatorLevel {
    /// Every value accepted from a request or a setting.
    pub const ALL: [Self; 3] = [Self::All, Self::Status, Self::None];

    /// Stable wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Status => "status",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a known creator level.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|level| level.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| CoreError::invalid("creator_level", "expected all, status or none"))
    }

    /// The subscription it gives the creator, if any.
    pub const fn subscription(self) -> Option<SubscriptionLevel> {
        match self {
            Self::All => Some(SubscriptionLevel::All),
            Self::Status => Some(SubscriptionLevel::Status),
            Self::None | Self::Unknown => None,
        }
    }

    /// Refuses a value this build does not know.
    pub fn validate(self, field: &'static str) -> Result<Self, CoreError> {
        if self == Self::Unknown {
            Err(CoreError::invalid(field, "expected all, status or none"))
        } else {
            Ok(self)
        }
    }
}

/// What a link points at.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// A pull request.
    Pr,
    /// An issue or ticket.
    Issue,
    /// A git branch.
    Branch,
    /// A commit SHA or URL.
    Commit,
    /// A worktree.
    Worktree,
    /// An agent session.
    Session,
    /// Any URL.
    Url,
    /// Something else.
    Other,
    /// A kind this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl LinkKind {
    /// Every known link kind.
    pub const ALL: [Self; 8] = [
        Self::Pr,
        Self::Issue,
        Self::Branch,
        Self::Commit,
        Self::Worktree,
        Self::Session,
        Self::Url,
        Self::Other,
    ];

    /// Wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pr => "pr",
            Self::Issue => "issue",
            Self::Branch => "branch",
            Self::Commit => "commit",
            Self::Worktree => "worktree",
            Self::Session => "session",
            Self::Url => "url",
            Self::Other => "other",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a known link kind.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| {
                CoreError::invalid(
                    "link kind",
                    "expected one of pr, issue, branch, commit, worktree, session, url, other",
                )
            })
    }
}

validated_string!(
    /// A link target, limited to 2048 bytes on one line.
    LinkTarget
);

impl LinkTarget {
    /// Parses a link target.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let target = single_line("link target", raw, limits::MAX_LINK_TARGET_LEN)?;
        if target.len() > limits::MAX_LINK_TARGET_LEN {
            return Err(CoreError::invalid(
                "link target",
                "must be at most 2048 bytes",
            ));
        }
        Ok(Self(target))
    }

    /// Whether interfaces may render this target as a clickable link.
    pub fn is_navigable(&self) -> bool {
        let lower = self.0.to_ascii_lowercase();
        ["http://", "https://", "mailto:"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    }
}

/// A typed link attached to an item.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "LinkWire")]
pub struct Link {
    /// What it points at.
    pub kind: LinkKind,
    /// Where it points.
    pub target: LinkTarget,
    /// Optional display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Deserialize)]
struct LinkWire {
    kind: LinkKind,
    target: LinkTarget,
    #[serde(default)]
    title: Option<String>,
}

impl TryFrom<LinkWire> for Link {
    type Error = CoreError;

    fn try_from(wire: LinkWire) -> Result<Self, Self::Error> {
        Self::new(wire.kind, wire.target, wire.title.as_deref())
    }
}

impl Link {
    /// Builds a validated link.
    pub fn new(kind: LinkKind, target: LinkTarget, title: Option<&str>) -> Result<Self, CoreError> {
        let title = title
            .map(|value| single_line("link title", value, limits::MAX_LINK_TITLE_LEN))
            .transpose()?;
        Ok(Self {
            kind,
            target,
            title,
        })
    }

    /// Parses the CLI spelling KIND=TARGET.
    pub fn parse_pair(raw: &str) -> Result<Self, CoreError> {
        let (kind, target) = raw
            .split_once('=')
            .ok_or_else(|| CoreError::invalid("link", "expected KIND=TARGET"))?;
        Self::new(LinkKind::parse(kind)?, LinkTarget::parse(target)?, None)
    }
}

/// Validates a link list's size and uniqueness.
pub fn validate_links(links: &[Link]) -> Result<(), CoreError> {
    if links.len() > limits::MAX_LINKS {
        return Err(CoreError::invalid("links", "at most 32 links"));
    }
    let mut seen = std::collections::HashSet::new();
    if links
        .iter()
        .any(|link| !seen.insert((link.kind, link.target.as_str())))
    {
        return Err(CoreError::invalid("links", "duplicate link"));
    }
    Ok(())
}

/// A filter on item ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerFilter {
    /// Any owner, including unowned items.
    #[default]
    Any,
    /// Items without an owner.
    Unowned,
    /// Items owned by this agent.
    Is(AgentId),
}

/// The list and event projection of an item; it omits description and links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemCard {
    /// Display values for a project.
    #[serde(flatten)]
    pub appearance: crate::appearance::ProjectAppearance,
    /// Stable task or project id.
    pub id: ItemId,
    /// The board containing the item.
    pub board_id: BoardId,
    /// Whether this item is a task or project.
    pub kind: ItemKind,
    /// Canonical task this task duplicates, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<DuplicateOf>,
    /// Shared board-local item number.
    pub number: u64,
    /// Optional client-selected idempotency key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<ItemKey>,
    /// Title.
    pub title: ItemTitle,
    /// Current status.
    pub status_id: StatusId,
    /// Agent this item is waiting on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<AgentRef>,
    /// Agent who asked the item to wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_by: Option<AgentRef>,
    /// Question sent to the agent this item is waiting on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_question: Option<String>,
    /// Structured question group for the active wait, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_questions: Option<Vec<crate::wait::WaitQuestion>>,
    /// Stable identity of the active wait group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_id: Option<WaitId>,
    /// When the current wait was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_since: Option<Timestamp>,
    /// Active waits on this item, ordered oldest first (`(since, wait_id)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<crate::wait::WaitCardEntry>,
    /// The current status's category, projected when the card is read or
    /// emitted (never stored), so reclassifying a status updates every card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_category: Option<crate::status::StatusCategory>,
    /// Position in the status column.
    pub rank: Rank,
    /// Current owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentRef>,
    /// Agents following this item, sorted by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscriber_ids: Vec<AgentId>,
    /// Number of agents following this item.
    #[serde(default)]
    pub subscriber_count: u64,
    /// Attachments on this item and its comments.
    #[serde(default)]
    pub attachment_count: u64,
    /// Priority.
    #[serde(default)]
    pub priority: Priority,
    /// Estimate in points; omitted when not estimated. It can be
    /// off the board's current scale (a scale change keeps it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<Estimate>,
    /// Due date; omitted when there is none. A project shows it as
    /// its target date. Read leniently: a stored value that is not a valid
    /// date reads as no due date, so one bad card never fails a list or a
    /// board view (the store's 0039 step logs how many cards had one).
    #[serde(
        default,
        deserialize_with = "lenient_due",
        skip_serializing_if = "Option::is_none"
    )]
    pub due: Option<DueDate>,
    /// Board label ids, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<crate::id::LabelId>,
    /// Pull requests implementing this task, sorted; omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<PullRequestRef>,
    /// Free-form fields, ordered by key (at most 32).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub fields: crate::field::ItemFields,
    /// Project associated with a task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// Current milestone projected onto a task card (never stored in card JSON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone: Option<Box<crate::milestone::MilestoneRef>>,
    /// Parent task for a task fan-out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<TaskId>,
    /// +1 on every effective item-row change.
    pub version: u64,
    /// Number of comments and progress notes.
    #[serde(default)]
    pub comment_count: u64,
    /// Number of child tasks; present for tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_count: Option<u64>,
    /// Number of direct child tasks not in a done status; present for tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_child_count: Option<u64>,
    /// Number of dependencies that are not done; omitted when there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_deps: Option<u64>,
    /// Number of task dependencies; omitted when there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dep_count: Option<u64>,
    /// Number of tasks in a project; present for projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_count: Option<u64>,
    /// Number of non-done tasks in a project; present for projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_task_count: Option<u64>,
    /// Who created the item.
    pub created_by: AgentRef,
    /// Creation time.
    pub created_at: Timestamp,
    /// Last item-row change time.
    pub updated_at: Timestamp,
    /// Last status transition time.
    pub status_changed_at: Timestamp,
    /// When a claim was last made, cleared on release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<Timestamp>,
    /// When the current owner last acted on this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_active_at: Option<Timestamp>,
    /// Set at assignment, at a claim, or when a move reopens a task.
    /// Absent on legacy rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_assigned_at: Option<Timestamp>,
    /// When the item entered a done status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<Timestamp>,
    /// Set on a tombstone: a keyed result's copy of an item that a later
    /// item or board delete removed. Its text is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

impl ItemCard {
    /// The clock used for staleness and ordering.
    pub fn owner_liveness_at(&self) -> Option<Timestamp> {
        self.owner_active_at.max(self.owner_assigned_at)
    }

    /// Start a new owner tenure, or clear both clocks on release.
    pub fn reset_owner_activity(&mut self, previous: Option<&AgentRef>, now: Timestamp) {
        if self.owner.as_ref().map(|o| o.id) != previous.map(|o| o.id) {
            self.owner_assigned_at = self.owner.as_ref().map(|_| now);
            self.owner_active_at = None;
        }
    }
}

/// Full item projection: card plus markdown description and links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemDetail {
    /// The card fields.
    #[serde(flatten)]
    pub card: ItemCard,
    /// Markdown description.
    #[serde(default)]
    pub description: Description,
    /// Current mentions in the title and description, omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<crate::mention::ItemMention>,
    /// Links attached to the item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// Agents following the item and the notification level they selected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribers: Vec<SubscriptionRef>,
    /// Tasks this task depends on, sorted by task number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<DependencyRef>,
    /// Tasks that depend on this task, sorted by board slug and task number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependents: Vec<DependencyRef>,
    /// Current task-to-task relations, read live at the same snapshot.
    #[serde(default)]
    pub relations: ItemRelations,
    /// Full views of all active waits on this item, ordered oldest first
    /// (`(since, wait_id)`). Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_waits: Vec<crate::wait::WaitView>,
}

/// Compact canonical reference carried on item cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateOf {
    /// Canonical task id.
    pub id: ItemId,
    /// Board containing the canonical task.
    pub board_id: BoardId,
    /// Canonical task's board-local number.
    pub number: u64,
}

/// Current display information for a related task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedItem {
    /// Related task id.
    pub id: ItemId,
    /// Board containing the related task.
    pub board_id: BoardId,
    /// Related task's board-local number.
    pub number: u64,
    /// Current title.
    pub title: ItemTitle,
    /// Current status category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_category: Option<crate::status::StatusCategory>,
}

/// The current display data of an item that `resolve_items` found for a
/// reference (feature `item.resolve_refs`): the [`RelatedItem`] fields, plus
/// the item's kind, its board's current slug and the status role, if set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefItem {
    /// Display values for a project.
    #[serde(flatten)]
    pub appearance: crate::appearance::ProjectAppearance,
    /// Item id.
    pub id: ItemId,
    /// Board that holds the item now.
    pub board_id: BoardId,
    /// Current slug of that board.
    pub board_slug: BoardSlug,
    /// Current board-local number.
    pub number: u64,
    /// Task or project.
    pub kind: ItemKind,
    /// Current title.
    pub title: ItemTitle,
    /// Current status category.
    pub status_category: crate::status::StatusCategory,
    /// The current status's system-defined role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_role: Option<crate::status::StatusRole>,
}

/// One reference that `resolve_items` resolved to a live item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRef {
    /// The reference exactly as the caller sent it.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The item it names now.
    pub item: RefItem,
}

/// Direction of a relation as seen from one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    /// This task duplicates the referenced task.
    Duplicates,
    /// The referenced task duplicates this task.
    DuplicatedBy,
    /// The tasks are related symmetrically.
    Related,
    /// A relation kind introduced by a newer protocol version.
    #[serde(other)]
    Unknown,
}

/// One relation as displayed from its owning task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relation {
    /// Direction or kind as displayed from the current task.
    pub kind: RelationKind,
    /// The other task.
    pub item: RelatedItem,
}

/// A task's complete, bounded relation projection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemRelations {
    /// Canonical task, when this task is a duplicate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<RelatedItem>,
    /// Tasks that duplicate this task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duplicates: Vec<RelatedItem>,
    /// Symmetric related tasks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<RelatedItem>,
}

/// A stored relation kind returned by relate/unrelate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationRecordKind {
    /// The first task duplicates the second.
    Duplicates,
    /// A symmetric task relation.
    Related,
    /// A relation kind introduced by a newer protocol version.
    #[serde(other)]
    Unknown,
}

/// The canonical stored key for a relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationRecord {
    /// Stored relation kind.
    pub kind: RelationRecordKind,
    /// Stored source endpoint (lexically first for `related`).
    pub a: ItemId,
    /// Stored target endpoint.
    pub b: ItemId,
}

/// Why a dependent could not have its dependency moved to a canonical task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepointReason {
    /// The new edge would introduce a dependency cycle.
    Cycle,
    /// The actor is not a member of the dependent's board.
    NotAMember,
    /// A reason introduced by a newer protocol version.
    #[serde(other)]
    Unknown,
}

/// A dependent whose dependency was skipped during a duplicate mark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotRepointed {
    /// Dependent task.
    pub item: RelatedItem,
    /// Why it stayed on the duplicate.
    pub reason: RepointReason,
}

/// Why a candidate subscriber was not copied to the canonical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationSubscriberReason {
    /// The agent is disabled or expired.
    Inactive,
    /// The agent is not a member of the canonical's board.
    NotAMember,
    /// The canonical already has 64 subscribers.
    Limit,
    /// A reason introduced by a newer protocol version.
    #[serde(other)]
    Unknown,
}

/// An agent who was not copied as a canonical subscriber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotSubscribedRelation {
    /// Candidate agent.
    pub agent: AgentRef,
    /// Why the candidate was skipped.
    pub reason: RelationSubscriberReason,
}

/// One dependency edge transferred while marking a duplicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyTransfer {
    /// Task that depended on the duplicate.
    pub dependent: RelatedItem,
    /// Canonical task now used by that dependency.
    pub to: RelatedItem,
}

/// Dependency transfers retained when a duplicate relation is cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearedRelation {
    /// The canonical task that was removed.
    pub canonical: RelatedItem,
    /// The most recent dependency transfers made by the mark operation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repointed: Vec<DependencyTransfer>,
}

/// One subscriber and its notification level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionRef {
    /// The subscribed agent.
    pub agent: AgentRef,
    /// Notifications selected by this subscriber.
    pub level: SubscriptionLevel,
}

/// Current display state for one task dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyRef {
    /// Stable task id.
    pub id: TaskId,
    /// Board-local task number.
    pub number: u64,
    /// Current title.
    pub title: ItemTitle,
    /// Current status id.
    pub status_id: StatusId,
    /// Whether the current status category is done.
    pub done: bool,
    /// Board identity when this task is on another board than the item detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<ItemBoard>,
}

/// Board identity for a task referenced from another board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemBoard {
    /// Stable board id.
    pub id: BoardId,
    /// Current normalized board slug.
    pub slug: BoardSlug,
}

/// The source identity returned after a task changes boards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemBoardSource {
    /// Board the task left.
    pub board_id: BoardId,
    /// Number the task had on that board.
    pub number: u64,
}

/// Same-board associations cleared as part of a board move.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearedItemAssociations {
    /// Source project, when the task had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<crate::ItemSnapshot>,
    /// Source parent, when the task had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<crate::ItemSnapshot>,
}

/// Result of moving a task to another board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemBoardMoved {
    /// The task after it received its destination identity.
    pub item: ItemCard,
    /// Source board-local identity.
    pub from: ItemBoardSource,
    /// Source labels that had no task-compatible name match on the destination.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_labels: Vec<crate::LabelSnapshot>,
    /// Same-board associations cleared by the move.
    #[serde(default)]
    pub cleared: ClearedItemAssociations,
    /// Active agents auto-joined to the destination, in agent-id order.
    #[serde(default)]
    pub joined: Vec<AgentRef>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the due-date work, case A4: only `YYYY-MM-DD` calendar dates from 1970 to 9999
    /// parse, on the wire too; the text form round-trips.
    #[test]
    fn due_date_parses_only_calendar_dates() {
        for good in [
            "1970-01-01",
            "2026-11-20",
            "2028-02-29",
            "2000-02-29",
            "9999-12-31",
        ] {
            let date = DueDate::parse(good).unwrap();
            assert_eq!(date.to_string(), good);
            let json = serde_json::to_string(&date).unwrap();
            assert_eq!(json, format!("\"{good}\""));
            assert_eq!(serde_json::from_str::<DueDate>(&json).unwrap(), date);
        }
        for bad in [
            "2026-02-30",
            "2026-2-3",
            "2026-11-20T10:00",
            "1969-12-31",
            "",
            "2026-13-01",
            "2026-00-10",
            "2026-04-31",
            "2100-02-29",
            "2026/11/20",
            " 2026-11-20",
            "+2026-1-20",
        ] {
            assert!(DueDate::parse(bad).is_err(), "{bad:?}");
            assert!(
                serde_json::from_str::<DueDate>(&format!("\"{bad}\"")).is_err(),
                "{bad:?}"
            );
        }
        assert!(serde_json::from_str::<DueDate>("20261120").is_err());
    }

    #[test]
    fn item_ids_serialize_as_typed_strings() {
        let task = ItemId::Task(TaskId::new());
        let project = ItemId::Project(ProjectId::new());
        for id in [task, project] {
            let json = serde_json::to_string(&id).unwrap();
            assert_eq!(serde_json::from_str::<ItemId>(&json).unwrap(), id);
        }
        assert!(matches!(task, ItemId::Task(_)));
        assert!(matches!(project, ItemId::Project(_)));
        assert!("brd_00000000000000000000000000".parse::<ItemId>().is_err());
    }

    #[test]
    fn titles_descriptions_and_keys_are_validated() {
        assert!(ItemTitle::parse("  ").is_err());
        assert!(ItemTitle::parse("two\nlines").is_err());
        assert!(Description::parse("# markdown\n\ntext").is_ok());
        assert!(Description::parse(&"x".repeat(64 * 1024 + 1)).is_err());
        assert_eq!(
            WaitingQuestion::parse("  need an answer  ")
                .unwrap()
                .as_str(),
            "need an answer"
        );
        assert!(WaitingQuestion::parse("  \n ").is_err());
        assert!(WaitingQuestion::parse(&"x".repeat(limits::MAX_WAITING_QUESTION_BYTES)).is_ok());
        assert!(
            WaitingQuestion::parse(&"x".repeat(limits::MAX_WAITING_QUESTION_BYTES + 1)).is_err()
        );
        assert!(ItemKey::parse("fanout/42:a.b_c-d").is_ok());
        assert!(ItemKey::parse("has space").is_err());
    }

    #[test]
    fn priority_orders_and_round_trips() {
        assert!(Priority::Urgent > Priority::High);
        assert!(Priority::None > Priority::Unknown);
        for priority in Priority::ALL {
            assert_eq!(Priority::from_level(priority.level()), priority);
            let json = serde_json::to_string(&priority).unwrap();
            assert_eq!(serde_json::from_str::<Priority>(&json).unwrap(), priority);
        }
        assert_eq!(
            serde_json::from_str::<Priority>("\"p0\"").unwrap(),
            Priority::Unknown
        );
    }

    #[test]
    fn links_validate_targets_titles_and_duplicates() {
        let link = Link::parse_pair("pr=https://github.com/o/r/pull/1").unwrap();
        assert_eq!(link.kind, LinkKind::Pr);
        assert!(link.target.is_navigable());
        assert!(
            !LinkTarget::parse("javascript:alert(1)")
                .unwrap()
                .is_navigable()
        );
        assert!(Link::parse_pair("nope").is_err());
        assert!(validate_links(&[link.clone(), link]).is_err());
        let too_long =
            serde_json::json!({"kind":"url","target":"https://x","title":"x".repeat(201)});
        assert!(serde_json::from_value::<Link>(too_long).is_err());
    }
}

/// A title text criterion (`find_items { title }`): 1 to
/// [`limits::MAX_TITLE_QUERY_CHARS`](crate::limits::MAX_TITLE_QUERY_CHARS)
/// characters, not blank, kept as given (spaces count).
///
/// [`TitleQuery::matches`] is the one definition of a match, which every
/// store and query uses: the title, Unicode-lowercased, contains the text,
/// Unicode-lowercased. A prefix is a substring at the start, so it matches too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleQuery {
    text: String,
    folded: String,
}

impl TitleQuery {
    /// Parses a title criterion.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        if raw.trim().is_empty() {
            return Err(CoreError::invalid("title", "must not be blank"));
        }
        if raw.chars().count() > crate::limits::MAX_TITLE_QUERY_CHARS {
            return Err(CoreError::invalid(
                "title",
                format!(
                    "at most {} characters",
                    crate::limits::MAX_TITLE_QUERY_CHARS
                ),
            ));
        }
        Ok(Self {
            text: raw.to_owned(),
            folded: raw.to_lowercase(),
        })
    }

    /// The criterion as given.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether `title` matches: it contains the criterion, ignoring case.
    pub fn matches(&self, title: &str) -> bool {
        if title.is_ascii() && self.folded.is_ascii() {
            // The common case, without allocating: ASCII case folding is
            // Unicode lowercasing for ASCII text.
            let (haystack, needle) = (title.as_bytes(), self.folded.as_bytes());
            return needle.len() <= haystack.len()
                && haystack
                    .windows(needle.len())
                    .any(|window| window.eq_ignore_ascii_case(needle));
        }
        title.to_lowercase().contains(&self.folded)
    }
}
