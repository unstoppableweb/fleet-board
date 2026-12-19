//! The filter structure: AND-ed terms, each a condition or
//! one level of OR group. Values stay text here (`@me`, `In Progress`,
//! `high`, `7d`); `filter::parse` validates their syntax per field, and
//! `filter::resolve` maps names to ids against a scope.

use serde::{Deserialize, Serialize};

/// A property a condition filters on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterField {
    /// The item's status (by name or id).
    Status,
    /// The current status's category.
    StatusCategory,
    /// The owner (`@me`, `none`).
    Owner,
    /// Who created the item.
    Creator,
    /// A subscriber.
    Subscriber,
    /// The agent the item waits on.
    WaitingOn,
    /// An agent mentioned in the title or description.
    Mentioned,
    /// A favorite of the signed-in agent.
    Favorite,
    /// The task's project (an item reference).
    Project,
    /// The task's parent (an item reference; `none` is top-level).
    Parent,
    /// The board (id or slug; a trailing `*` is a slug prefix).
    Board,
    /// The priority, ordered none < low < medium < high < urgent.
    Priority,
    /// The estimate in points; `none` is "not estimated".
    Estimate,
    /// The due date: a date, `overdue`, `soon` or `none`.
    Due,
    /// A label or label group.
    Label,
    /// Has open dependencies.
    Blocked,
    /// Has at least one pull request.
    HasPr,
    /// Has at least one attachment.
    HasAttachments,
    /// Has sub-tasks.
    HasSubtasks,
    /// An exact pull-request reference.
    Pr,
    /// A repository any of whose pull requests the item carries.
    Repo,
    /// A free-form `key=value` field (`key` names it).
    Field,
    /// Title text (case-insensitive substring).
    Title,
    /// Creation time.
    Created,
    /// Last change time.
    Updated,
    /// Last status change time.
    StatusChanged,
    /// Completion time.
    Completed,
    /// The owner has been inactive for longer than a duration.
    Stale,
    /// The owner agent's state.
    OwnerState,
}

/// How a condition compares its field with its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    /// Equals the one value (for a set field: contains it).
    Is,
    /// Differs from the one value (for a set field: lacks it).
    IsNot,
    /// Equals any of the values (for a set field: contains any).
    AnyOf,
    /// Equals none of the values (for a set field: contains none).
    NoneOf,
    /// Has no value (no owner, no labels, top-level, …).
    Empty,
    /// Has a value.
    NotEmpty,
    /// The board's slug starts with the value.
    Prefix,
    /// The priority or estimate is at least the value (an item with no
    /// estimate does not match).
    AtLeast,
    /// The priority or estimate is at most the value (an item with no
    /// estimate does not match).
    AtMost,
    /// The labels include any of the values.
    IncludesAny,
    /// The labels include every value.
    IncludesAll,
    /// The labels include none of the values.
    IncludesNone,
    /// The title contains the value.
    Contains,
    /// The time is before the value.
    Before,
    /// The time is after the value.
    After,
    /// A boolean property is true.
    True,
    /// A boolean property is false.
    False,
    /// Inactive for longer than the duration (`stale`).
    LongerThan,
}

/// One condition: `field op values`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    /// What is filtered.
    pub field: FilterField,
    /// The free-form field's key, for `field` conditions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The comparison.
    pub op: FilterOp,
    /// The values, as text (empty for `empty`, `not_empty`, `true`, `false`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
}

/// One AND-ed term: a condition, or a group of conditions of which any holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Term {
    /// One level of OR: any of these conditions.
    Any {
        /// The alternatives (at least two).
        any: Vec<Condition>,
    },
    /// A single condition.
    Condition(Condition),
}

/// A whole filter: every term holds. Empty means no conditions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterExpr {
    /// The AND-ed terms, in the order written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<Term>,
}

impl FilterExpr {
    /// Every condition, including those inside OR groups, in order.
    pub fn conditions(&self) -> impl Iterator<Item = &Condition> {
        self.all.iter().flat_map(|term| match term {
            Term::Condition(condition) => std::slice::from_ref(condition).iter(),
            Term::Any { any } => any.iter(),
        })
    }
}

/// Whether a condition can be decided from an item card alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredicateClass {
    /// Every input is on the card: a client can add or drop a card on an
    /// event without asking the daemon again.
    Card,
    /// Needs the daemon: favorites, mentions, relative times, staleness, owner state
    /// and title text. A client re-queries on related events and on a
    /// bounded clock tick.
    Server,
}

impl Condition {
    pub(super) fn is_favorite_me(&self) -> bool {
        self.field == FilterField::Favorite
            && self.key.is_none()
            && self.op == FilterOp::Is
            && self.values == ["me"]
    }

    /// The condition's class ("Live membership").
    pub fn class(&self) -> PredicateClass {
        match self.field {
            FilterField::Mentioned
            | FilterField::Favorite
            | FilterField::Stale
            | FilterField::OwnerState
            | FilterField::Title => PredicateClass::Server,
            // `overdue` and `soon` depend on the reference date ("today").
            FilterField::Due => {
                if self
                    .values
                    .iter()
                    .any(|value| matches!(value.as_str(), "overdue" | "soon"))
                {
                    PredicateClass::Server
                } else {
                    PredicateClass::Card
                }
            }
            FilterField::Created
            | FilterField::Updated
            | FilterField::StatusChanged
            | FilterField::Completed => {
                if self
                    .values
                    .iter()
                    .any(|value| super::parse::is_relative_duration(value))
                {
                    PredicateClass::Server
                } else {
                    PredicateClass::Card
                }
            }
            _ => PredicateClass::Card,
        }
    }
}
