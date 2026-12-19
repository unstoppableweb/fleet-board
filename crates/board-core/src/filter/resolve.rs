//! Name resolution: a parsed filter's text values become ids against a
//! scope's [`Catalog`], which the daemon assembles from its store (only the
//! names a filter mentions are looked up). Pure, so it is tested without a
//! store, and every interface resolves the same way.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::ast::{Condition, FilterExpr, FilterField, FilterOp, PredicateClass, Term};
use super::parse::{absolute_millis, duration_secs};
use crate::id::{AgentId, BoardId, LabelId, StatusId};
use crate::item::ItemId;
use crate::item::Priority;
use crate::status::StatusCategory;
use crate::{AgentState, Timestamp};

/// A board in the scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogBoard {
    /// The board.
    pub id: BoardId,
    /// Its current slug.
    pub slug: String,
}

/// A status of a board in the scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogStatus {
    /// The status.
    pub id: StatusId,
    /// Its name.
    pub name: String,
}

/// A label of a board in the scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogLabel {
    /// The label.
    pub id: LabelId,
    /// Its name.
    pub name: String,
    /// The label group it belongs to, itself a label.
    pub group: Option<LabelId>,
}

/// What a filter resolves against: the scope's boards, statuses and labels,
/// the agents and items the filter names (looked up by the caller), the
/// caller for `@me`, and the time relative values count back from.
#[derive(Debug, Clone)]
pub struct Catalog {
    /// The caller, for `@me` and `favorite:me`.
    pub me: Option<AgentId>,
    /// Now.
    pub now: Timestamp,
    /// The reference date for `due:overdue` and `due:soon`: the
    /// caller's local date, or the UTC date of `now` by default.
    pub today: crate::DueDate,
    /// Every board in the scope.
    pub boards: Vec<CatalogBoard>,
    /// Every status of those boards.
    pub statuses: Vec<CatalogStatus>,
    /// Every label of those boards.
    pub labels: Vec<CatalogLabel>,
    /// Agents named by the filter: the value as written (`@name` or id) to the agent.
    pub agents: BTreeMap<String, AgentId>,
    /// Items named by the filter (`#12`, `web#12`, an id) to the item.
    pub items: BTreeMap<String, ItemId>,
}

impl Catalog {
    /// An empty catalog at `now`, for `me`.
    pub fn new(me: Option<AgentId>, now: Timestamp) -> Self {
        Self {
            me,
            now,
            today: crate::DueDate::utc_date(now),
            boards: Vec::new(),
            statuses: Vec::new(),
            labels: Vec::new(),
            agents: BTreeMap::new(),
            items: BTreeMap::new(),
        }
    }
}

/// A condition's values, resolved to ids and comparable types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "values", rename_all = "snake_case")]
pub enum ResolvedValues {
    /// No values (`empty`, `not_empty`, `true`, `false`).
    None,
    /// Status ids (a name matches the like-named status on every board in scope).
    Statuses(Vec<StatusId>),
    /// Status categories.
    Categories(Vec<StatusCategory>),
    /// Agent ids (`@me` resolved to the caller).
    Agents(Vec<AgentId>),
    /// Item ids (projects, parents).
    Items(Vec<ItemId>),
    /// Board ids (a slug prefix resolved to every matching board in scope).
    Boards(Vec<BoardId>),
    /// Priorities.
    Priorities(Vec<Priority>),
    /// Estimates in points.
    Estimates(Vec<u8>),
    /// Due date values, with `overdue` and `soon` resolved against
    /// the reference date.
    Dues(Vec<DueValue>),
    /// Label slots: each value is a set (a label, or a group and its members).
    Labels(Vec<Vec<LabelId>>),
    /// Canonical `owner/repo#n` pull requests.
    PullRequests(Vec<String>),
    /// Canonical `owner/repo` repositories.
    Repos(Vec<String>),
    /// Free-form field values (the condition's `key` names the field).
    FieldValues(Vec<String>),
    /// Title text, matched case-insensitively.
    Text(Vec<String>),
    /// Times in milliseconds since the epoch (relative values counted back from now).
    Times(Vec<i64>),
    /// A duration in seconds.
    Seconds(u64),
    /// Agent states.
    OwnerStates(Vec<AgentState>),
}

/// One resolved due date value. `overdue` and `soon` hold only for
/// an item that is not completed (no completion time), as the marks do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DueValue {
    /// That day.
    Day {
        /// The date.
        date: crate::DueDate,
    },
    /// Before `today`, and not completed.
    Overdue {
        /// The reference date.
        today: crate::DueDate,
    },
    /// From `from` to `to` (today and 7 days after it), and not completed.
    Soon {
        /// The first day.
        from: crate::DueDate,
        /// The last day.
        to: crate::DueDate,
    },
}

impl DueValue {
    /// Whether an item with this due date (and completion) matches.
    pub fn matches(self, due: Option<crate::DueDate>, completed: bool) -> bool {
        let Some(due) = due else { return false };
        match self {
            Self::Day { date } => due == date,
            Self::Overdue { today } => !completed && due < today,
            Self::Soon { from, to } => !completed && from <= due && due <= to,
        }
    }

    /// The day of a `Day` value (the bound of `>=` and `<=`).
    pub fn day(self) -> Option<crate::DueDate> {
        match self {
            Self::Day { date } => Some(date),
            _ => None,
        }
    }
}

/// One resolved condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCondition {
    /// What is filtered.
    pub field: FilterField,
    /// The free-form field's key, for `field` conditions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The comparison.
    pub op: FilterOp,
    /// The values.
    pub values: ResolvedValues,
    /// Whether a card alone decides it.
    pub class: PredicateClass,
}

/// One resolved AND-ed term.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResolvedTerm {
    /// Any of these.
    Any {
        /// The alternatives.
        any: Vec<ResolvedCondition>,
    },
    /// One condition.
    Condition(ResolvedCondition),
}

/// A filter with every name resolved; what stores and evaluators run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedFilter {
    /// The AND-ed terms.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<ResolvedTerm>,
}

/// A value that names nothing in the scope.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ResolveError {
    /// The field of the condition.
    pub field: FilterField,
    /// The value as written.
    pub value: String,
    /// One sentence for a person.
    pub message: String,
}

fn unknown(field: FilterField, value: &str, what: &str) -> ResolveError {
    ResolveError {
        field,
        value: value.to_owned(),
        message: format!("No {what} named \"{value}\" in the scope."),
    }
}

/// Resolves every value of `expr` against `catalog`.
pub fn resolve(expr: &FilterExpr, catalog: &Catalog) -> Result<ResolvedFilter, ResolveError> {
    let all = expr
        .all
        .iter()
        .map(|term| {
            Ok(match term {
                Term::Condition(condition) => {
                    ResolvedTerm::Condition(resolve_condition(condition, catalog)?)
                }
                Term::Any { any } => ResolvedTerm::Any {
                    any: any
                        .iter()
                        .map(|c| resolve_condition(c, catalog))
                        .collect::<Result<_, _>>()?,
                },
            })
        })
        .collect::<Result<_, ResolveError>>()?;
    Ok(ResolvedFilter { all })
}

fn agent(field: FilterField, value: &str, catalog: &Catalog) -> Result<AgentId, ResolveError> {
    if value == "@me" {
        return catalog.me.ok_or_else(|| ResolveError {
            field,
            value: value.to_owned(),
            message: "@me needs a signed-in caller.".to_owned(),
        });
    }
    catalog
        .agents
        .get(value)
        .copied()
        .ok_or_else(|| unknown(field, value, "agent"))
}

/// A keyword value through its serde name (the parser has already checked it).
fn keyword<T: serde::de::DeserializeOwned>(value: &str, fallback: T) -> T {
    serde_json::from_value(serde_json::Value::String(value.to_owned())).unwrap_or(fallback)
}

fn resolve_condition(
    condition: &Condition,
    catalog: &Catalog,
) -> Result<ResolvedCondition, ResolveError> {
    let field = condition.field;
    let values = &condition.values;
    if field == FilterField::Favorite && !condition.is_favorite_me() {
        return Err(ResolveError {
            field,
            value: values.join(","),
            message: "Favorites accept only favorite:me.".to_owned(),
        });
    }
    let resolved = if values.is_empty() {
        ResolvedValues::None
    } else {
        match field {
            FilterField::Status => {
                let mut ids = Vec::new();
                for value in values {
                    let before = ids.len();
                    for status in &catalog.statuses {
                        if status.name.eq_ignore_ascii_case(value)
                            || status.id.to_string() == *value
                        {
                            ids.push(status.id);
                        }
                    }
                    if ids.len() == before {
                        return Err(unknown(field, value, "status"));
                    }
                }
                ResolvedValues::Statuses(ids)
            }
            FilterField::StatusCategory => ResolvedValues::Categories(
                values
                    .iter()
                    .map(|v| keyword(v, StatusCategory::Unknown))
                    .collect(),
            ),
            FilterField::Owner
            | FilterField::Creator
            | FilterField::Subscriber
            | FilterField::WaitingOn
            | FilterField::Mentioned => ResolvedValues::Agents(
                values
                    .iter()
                    .map(|v| agent(field, v, catalog))
                    .collect::<Result<_, _>>()?,
            ),
            FilterField::Favorite => {
                let caller = catalog.me.ok_or_else(|| ResolveError {
                    field,
                    value: "me".to_owned(),
                    message: "favorite:me needs a signed-in caller.".to_owned(),
                })?;
                ResolvedValues::Agents(vec![caller])
            }
            FilterField::Project | FilterField::Parent => ResolvedValues::Items(
                values
                    .iter()
                    .map(|v| {
                        catalog
                            .items
                            .get(v)
                            .copied()
                            .ok_or_else(|| unknown(field, v, "item"))
                    })
                    .collect::<Result<_, _>>()?,
            ),
            FilterField::Board => {
                let mut ids = BTreeSet::new();
                for value in values {
                    for board in &catalog.boards {
                        let hit = if condition.op == FilterOp::Prefix {
                            board.slug.starts_with(value.as_str())
                        } else {
                            board.slug == *value || board.id.to_string() == *value
                        };
                        if hit {
                            ids.insert(board.id);
                        }
                    }
                }
                // A board outside the scope (or a prefix that matches none) narrows to nothing.
                ResolvedValues::Boards(ids.into_iter().collect())
            }
            FilterField::Priority => ResolvedValues::Priorities(
                values
                    .iter()
                    .map(|v| keyword(v, Priority::Unknown))
                    .collect(),
            ),
            // The parser validated each value: a date, `overdue` or `soon`.
            FilterField::Due => ResolvedValues::Dues(
                values
                    .iter()
                    .filter_map(|v| match v.as_str() {
                        "overdue" => Some(DueValue::Overdue {
                            today: catalog.today,
                        }),
                        "soon" => Some(DueValue::Soon {
                            from: catalog.today,
                            to: catalog
                                .today
                                .add_days(crate::DueDate::SOON_DAYS)
                                .unwrap_or(catalog.today),
                        }),
                        date => crate::DueDate::parse(date)
                            .ok()
                            .map(|date| DueValue::Day { date }),
                    })
                    .collect(),
            ),
            // The parser validated each value (0 to 64).
            FilterField::Estimate => ResolvedValues::Estimates(
                values
                    .iter()
                    .filter_map(|v| crate::Estimate::parse(v).ok().map(crate::Estimate::points))
                    .collect(),
            ),
            FilterField::Label => {
                let mut slots = Vec::new();
                for value in values {
                    // The fold of `LabelName::fold`: Unicode lowercase.
                    let folded = value.to_lowercase();
                    let matched: Vec<&CatalogLabel> = catalog
                        .labels
                        .iter()
                        .filter(|l| l.name.to_lowercase() == folded || l.id.to_string() == *value)
                        .collect();
                    if matched.is_empty() {
                        return Err(unknown(field, value, "label"));
                    }
                    let mut slot: BTreeSet<LabelId> = BTreeSet::new();
                    for label in matched {
                        slot.insert(label.id);
                        // A group's members count as the group.
                        for member in catalog.labels.iter().filter(|l| l.group == Some(label.id)) {
                            slot.insert(member.id);
                        }
                    }
                    slots.push(slot.into_iter().collect());
                }
                ResolvedValues::Labels(slots)
            }
            FilterField::Pr => ResolvedValues::PullRequests(values.clone()),
            FilterField::Repo => ResolvedValues::Repos(values.clone()),
            FilterField::Field => ResolvedValues::FieldValues(values.clone()),
            FilterField::Title => ResolvedValues::Text(values.clone()),
            FilterField::Created
            | FilterField::Updated
            | FilterField::StatusChanged
            | FilterField::Completed => ResolvedValues::Times(
                values
                    .iter()
                    .map(|v| match duration_secs(v) {
                        Some(secs) => catalog.now.0.saturating_sub(
                            i64::try_from(secs)
                                .unwrap_or(i64::MAX)
                                .saturating_mul(1_000),
                        ),
                        None => absolute_millis(v).unwrap_or(0),
                    })
                    .collect(),
            ),
            FilterField::Stale => {
                ResolvedValues::Seconds(values.first().and_then(|v| duration_secs(v)).unwrap_or(0))
            }
            FilterField::OwnerState => ResolvedValues::OwnerStates(
                values
                    .iter()
                    .map(|v| keyword(v, AgentState::Unknown))
                    .collect(),
            ),
            FilterField::Blocked
            | FilterField::HasPr
            | FilterField::HasAttachments
            | FilterField::HasSubtasks => ResolvedValues::None,
        }
    };
    Ok(ResolvedCondition {
        field,
        key: condition.key.clone(),
        op: condition.op,
        values: resolved,
        class: condition.class(),
    })
}
