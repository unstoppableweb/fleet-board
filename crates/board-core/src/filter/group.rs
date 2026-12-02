//! Grouping and facets.
//!
//! - [`GroupBy`] names a property on the wire: `status`, `status_category`,
//!   `owner`, `priority`, `label_group:NAME`, `project`, `parent` or `board`.
//! - [`resolve_group_by`] resolves a label group's name against a scope's
//!   catalog, giving a [`Grouping`].
//! - Each group has a text key (an id, a keyword, or [`NONE_KEY`]).
//!   [`Grouping::key_condition`] turns a key into a card-evaluable filter
//!   condition, so a group's page is a filtered query.
//!   [`Grouping::keys_of`] gives the groups a card is in.
//! - [`other_filters`] removes the conditions on one property from a filter,
//!   for `facet_counts`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ast::{FilterField, FilterOp, PredicateClass};
use super::resolve::{
    Catalog, ResolveError, ResolvedCondition, ResolvedFilter, ResolvedTerm, ResolvedValues,
};
use crate::cursor::Cursor;
use crate::id::{AgentId, BoardId, LabelId, StatusId};
use crate::item::{ItemCard, ItemId, Priority};
use crate::page::PageToken;
use crate::status::StatusCategory;

/// The key of the group of items without a value for the property. These
/// items have no owner, project, parent or member label of the label group.
/// For `priority`, `none` is the `none` level.
pub const NONE_KEY: &str = "none";

/// A property that `query_items` groups by and `facet_counts` counts. On the
/// wire it is one word, and a label group carries its name after a colon
/// (`label_group:area`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GroupBy {
    /// The status (one group for each status of each board in scope).
    Status,
    /// The current status's category.
    StatusCategory,
    /// The owner.
    Owner,
    /// The priority.
    Priority,
    /// The member labels of the label group with this name.
    LabelGroup(String),
    /// The task's project.
    Project,
    /// The task's parent.
    Parent,
    /// The board.
    Board,
}

impl GroupBy {
    /// Whether the property reads only the status (and so its board).
    pub fn on_status(&self) -> bool {
        matches!(self, Self::Status | Self::StatusCategory | Self::Board)
    }
}

impl fmt::Display for GroupBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Status => "status",
            Self::StatusCategory => "status_category",
            Self::Owner => "owner",
            Self::Priority => "priority",
            Self::LabelGroup(name) => return write!(f, "label_group:{name}"),
            Self::Project => "project",
            Self::Parent => "parent",
            Self::Board => "board",
        })
    }
}

/// A grouping name that is not one of [`GroupBy`]'s.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "unknown grouping \"{0}\": use status, status_category, owner, priority, label_group:NAME, project, parent or board"
)]
pub struct UnknownGroupBy(pub String);

impl FromStr for GroupBy {
    type Err = UnknownGroupBy;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some(name) = text.strip_prefix("label_group:") {
            let chars = name.chars().count();
            if chars == 0 || chars > crate::limits::MAX_LABEL_NAME_LEN {
                return Err(UnknownGroupBy(text.to_owned()));
            }
            return Ok(Self::LabelGroup(name.to_owned()));
        }
        Ok(match text {
            "status" => Self::Status,
            "status_category" => Self::StatusCategory,
            "owner" => Self::Owner,
            "priority" => Self::Priority,
            "project" => Self::Project,
            "parent" => Self::Parent,
            "board" => Self::Board,
            _ => return Err(UnknownGroupBy(text.to_owned())),
        })
    }
}

impl Serialize for GroupBy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for GroupBy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// A [`GroupBy`] with its label group resolved: what stores group by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grouping {
    /// The status.
    Status,
    /// The status category.
    StatusCategory,
    /// The owner.
    Owner,
    /// The priority.
    Priority,
    /// A label group: each member label is one group.
    LabelGroup {
        /// The group labels with the name (one for each board in scope that has it).
        groups: Vec<LabelId>,
        /// Their member labels, sorted.
        members: Vec<LabelId>,
    },
    /// The task's project.
    Project,
    /// The task's parent.
    Parent,
    /// The board.
    Board,
}

/// A group key that the grouping does not have.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("\"{key}\" is not a group of this grouping")]
pub struct UnknownGroupKey {
    /// The key as given.
    pub key: String,
}

/// Resolves a [`GroupBy`] against a scope's catalog. A label group's name
/// matches like-named labels on every board in scope (case-insensitively),
/// and its members are the labels whose group is one of them.
pub fn resolve_group_by(group_by: &GroupBy, catalog: &Catalog) -> Result<Grouping, ResolveError> {
    Ok(match group_by {
        GroupBy::Status => Grouping::Status,
        GroupBy::StatusCategory => Grouping::StatusCategory,
        GroupBy::Owner => Grouping::Owner,
        GroupBy::Priority => Grouping::Priority,
        GroupBy::Project => Grouping::Project,
        GroupBy::Parent => Grouping::Parent,
        GroupBy::Board => Grouping::Board,
        GroupBy::LabelGroup(name) => {
            // The fold of `LabelName::fold`: Unicode lowercase.
            let folded = name.to_lowercase();
            let mut groups: Vec<LabelId> = catalog
                .labels
                .iter()
                .filter(|label| label.name.to_lowercase() == folded)
                .map(|label| label.id)
                .collect();
            if groups.is_empty() {
                return Err(ResolveError {
                    field: FilterField::Label,
                    value: name.clone(),
                    message: format!("No label group named \"{name}\" in the scope."),
                });
            }
            groups.sort_unstable();
            let mut members: Vec<LabelId> = catalog
                .labels
                .iter()
                .filter(|label| label.group.is_some_and(|group| groups.contains(&group)))
                .map(|label| label.id)
                .collect();
            members.sort_unstable();
            members.dedup();
            Grouping::LabelGroup { groups, members }
        }
    })
}

fn parse_key<T: FromStr>(key: &str) -> Result<T, UnknownGroupKey> {
    key.parse().map_err(|_| UnknownGroupKey {
        key: key.to_owned(),
    })
}

fn condition(field: FilterField, op: FilterOp, values: ResolvedValues) -> ResolvedCondition {
    ResolvedCondition {
        field,
        key: None,
        op,
        values,
        class: PredicateClass::Card,
    }
}

impl Grouping {
    /// Whether the grouping reads only the status (and so its board).
    pub fn on_status(&self) -> bool {
        matches!(self, Self::Status | Self::StatusCategory | Self::Board)
    }

    /// Whether some items can have no value, so the grouping has a
    /// [`NONE_KEY`] group (owner, project, parent and label group).
    pub fn has_none(&self) -> bool {
        matches!(
            self,
            Self::Owner | Self::Project | Self::Parent | Self::LabelGroup { .. }
        )
    }

    /// The condition that holds exactly for the items of the group `key`.
    /// It is card-evaluable, so a client can check a card against a group.
    pub fn key_condition(&self, key: &str) -> Result<ResolvedCondition, UnknownGroupKey> {
        let none = key == NONE_KEY && self.has_none();
        Ok(match self {
            Self::Status => condition(
                FilterField::Status,
                FilterOp::Is,
                ResolvedValues::Statuses(vec![parse_key::<StatusId>(key)?]),
            ),
            Self::StatusCategory => {
                let category: StatusCategory = serde_json::from_value(key.into())
                    .ok()
                    .filter(|category| *category != StatusCategory::Unknown)
                    .ok_or_else(|| UnknownGroupKey {
                        key: key.to_owned(),
                    })?;
                condition(
                    FilterField::StatusCategory,
                    FilterOp::Is,
                    ResolvedValues::Categories(vec![category]),
                )
            }
            Self::Owner if none => {
                condition(FilterField::Owner, FilterOp::Empty, ResolvedValues::None)
            }
            Self::Owner => condition(
                FilterField::Owner,
                FilterOp::Is,
                ResolvedValues::Agents(vec![parse_key::<AgentId>(key)?]),
            ),
            Self::Priority => {
                let level = Priority::ALL
                    .into_iter()
                    .find(|priority| priority.as_str() == key)
                    .ok_or_else(|| UnknownGroupKey {
                        key: key.to_owned(),
                    })?;
                condition(
                    FilterField::Priority,
                    FilterOp::Is,
                    ResolvedValues::Priorities(vec![level]),
                )
            }
            Self::LabelGroup { members, .. } if none => condition(
                FilterField::Label,
                FilterOp::IncludesNone,
                ResolvedValues::Labels(vec![members.clone()]),
            ),
            Self::LabelGroup { members, .. } => {
                let label = parse_key::<LabelId>(key)?;
                if !members.contains(&label) {
                    return Err(UnknownGroupKey {
                        key: key.to_owned(),
                    });
                }
                condition(
                    FilterField::Label,
                    FilterOp::IncludesAny,
                    ResolvedValues::Labels(vec![vec![label]]),
                )
            }
            Self::Project | Self::Parent => {
                let field = if *self == Self::Project {
                    FilterField::Project
                } else {
                    FilterField::Parent
                };
                if none {
                    condition(field, FilterOp::Empty, ResolvedValues::None)
                } else {
                    condition(
                        field,
                        FilterOp::Is,
                        ResolvedValues::Items(vec![parse_key::<ItemId>(key)?]),
                    )
                }
            }
            Self::Board => condition(
                FilterField::Board,
                FilterOp::Is,
                ResolvedValues::Boards(vec![parse_key::<BoardId>(key)?]),
            ),
        })
    }

    /// The keys of the groups a card is in. A card is in exactly one group,
    /// except for a label group: a card with two member labels is in both.
    /// The status category comes from `card.status_category`.
    pub fn keys_of(&self, card: &ItemCard) -> Vec<String> {
        let or_none = |value: Option<String>| vec![value.unwrap_or_else(|| NONE_KEY.to_owned())];
        match self {
            Self::Status => vec![card.status_id.to_string()],
            Self::StatusCategory => vec![
                card.status_category
                    .map_or_else(|| "unknown".to_owned(), category_key),
            ],
            Self::Owner => or_none(card.owner.as_ref().map(|owner| owner.id.to_string())),
            Self::Priority => vec![card.priority.as_str().to_owned()],
            Self::LabelGroup { members, .. } => {
                let keys: Vec<String> = card
                    .labels
                    .iter()
                    .filter(|label| members.contains(label))
                    .map(ToString::to_string)
                    .collect();
                if keys.is_empty() {
                    vec![NONE_KEY.to_owned()]
                } else {
                    keys
                }
            }
            Self::Project => or_none(card.project_id.map(|id| ItemId::from(id).to_string())),
            Self::Parent => or_none(card.parent_id.map(|id| ItemId::from(id).to_string())),
            Self::Board => vec![card.board_id.to_string()],
        }
    }

    /// Whether a condition is on this grouping's property, for
    /// [`other_filters`]. For a label group, that is a `label` condition that
    /// names the group or one of its members.
    fn reads(&self, condition: &ResolvedCondition) -> bool {
        let field = match self {
            Self::Status => FilterField::Status,
            Self::StatusCategory => FilterField::StatusCategory,
            Self::Owner => FilterField::Owner,
            Self::Priority => FilterField::Priority,
            Self::Project => FilterField::Project,
            Self::Parent => FilterField::Parent,
            Self::Board => FilterField::Board,
            Self::LabelGroup { groups, members } => {
                return condition.field == FilterField::Label
                    && match &condition.values {
                        ResolvedValues::Labels(slots) => slots
                            .iter()
                            .flatten()
                            .any(|id| groups.contains(id) || members.contains(id)),
                        _ => false,
                    };
            }
        };
        condition.field == field
    }
}

/// The wire key of a status category.
pub fn category_key(category: StatusCategory) -> String {
    serde_json::to_value(category)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The filter without the terms on one property: what `facet_counts` counts
/// under. This function removes each condition on the property. It also
/// removes each OR group with at least one condition on the property,
/// because such a group is not one of the "other" filters.
pub fn other_filters(filter: &ResolvedFilter, property: &Grouping) -> ResolvedFilter {
    ResolvedFilter {
        all: filter
            .all
            .iter()
            .filter(|term| match term {
                ResolvedTerm::Condition(condition) => !property.reads(condition),
                ResolvedTerm::Any { any } => !any.iter().any(|c| property.reads(c)),
            })
            .cloned()
            .collect(),
    }
}

/// One group of a grouped `query_items` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemGroup {
    /// The group's key: an id, a keyword (`active`, `urgent`) or `none`.
    pub key: String,
    /// A display name, when the key is an id: the status or label name, the
    /// owner's handle, the board slug, the project or parent title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// How many items the filter matches in the group.
    pub total: u64,
    /// The group's first page, in the query's order (absent with sub-groups).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ItemCard>,
    /// The token for the group's next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<PageToken>,
    /// With `sub_group_by`: the sub-groups, each in the same shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sub_groups: Vec<ItemGroup>,
}

/// The groups of a grouped query, from one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupedPage {
    /// The groups, in the group order.
    pub groups: Vec<ItemGroup>,
    /// Some groups or sub-groups are left out (the limits).
    pub truncated: bool,
    /// The cursor the snapshot is consistent with.
    pub cursor: Cursor,
}

/// One value of a facet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetValue {
    /// The value's group key.
    pub key: String,
    /// A display name, as for [`ItemGroup::name`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// How many items have the value under the other filters.
    pub count: u64,
}

/// The result of `facet_counts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetCounts {
    /// The values, in the group order of the property.
    pub values: Vec<FacetValue>,
    /// How many items the full filter matches.
    pub total: u64,
    /// How many items of the scope and kind the full filter excludes.
    pub hidden_by_filters: u64,
    /// Some values are left out (the limit on groups).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// The cursor the counts are consistent with.
    pub cursor: Cursor,
}
