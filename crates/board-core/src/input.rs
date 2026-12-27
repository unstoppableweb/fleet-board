//! Validated inputs for board, status, item, ownership, subscriber and label mutations.

use serde::{Deserialize, Serialize};

use crate::agent::AgentState;
use crate::error::CoreError;
use crate::id::{AgentId, BoardId, LabelId, ProjectId, StatusId, TaskId};
use crate::item::{
    Description, ItemId, ItemKey, ItemKind, ItemTitle, Link, OwnerFilter, Priority,
    SubscriptionLevel, WaitingQuestion, validate_links,
};
use crate::label::{LabelAppliesTo, LabelRef};
use crate::limits;
use crate::refs::{PullRequestRef, RepoRef};
use crate::status::{Color, StatusCategory, StatusName};
use crate::text::{multi_line, validated_string};
use crate::time::Timestamp;
use crate::wait::{WaitAnswer, WaitQuestion, render_wait_questions};

/// Ordering used by item-list and find queries.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemSort {
    /// Existing status/rank order.
    #[default]
    Rank,
    /// Least recently active owners first, with unowned items last.
    Activity,
    /// Oldest active wait first for the queried recipient (`find_items { waiting_on }`).
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Waiting,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates take a reference"
)]
fn is_rank_sort(sort: &ItemSort) -> bool {
    *sort == ItemSort::Rank
}

pub use crate::board::{BoardPatch, NewBoard};
pub use crate::label::{LabelPatch, NewLabel};

/// A status to create as part of a board or status mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewStatus {
    /// Display name, unique within the board's status set.
    pub name: StatusName,
    /// Stable meaning.
    pub category: StatusCategory,
    /// Optional display color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
}

impl NewStatus {
    /// Validates the category enum value.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.category == StatusCategory::Unknown {
            return Err(CoreError::invalid(
                "category",
                "must be a known status category",
            ));
        }
        Ok(())
    }
}

/// `update_status`: fields absent from the patch are unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusPatch {
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<StatusName>,
    /// New category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<StatusCategory>,
    /// New color or `Some(None)` to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<Option<Color>>,
}

impl StatusPatch {
    /// Whether no fields were supplied.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Validates category values.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.category == Some(StatusCategory::Unknown) {
            return Err(CoreError::invalid(
                "category",
                "must be a known status category",
            ));
        }
        Ok(())
    }
}

/// Where to put an item in its target status column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Position {
    /// First in the column.
    Top,
    /// Last in the column.
    #[default]
    Bottom,
    /// Immediately before this item.
    Before(ItemId),
    /// Immediately after this item.
    After(ItemId),
}

/// Initial values for creating either kind of item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewItem {
    /// Initial appearance for a project.
    #[serde(flatten)]
    pub appearance: crate::appearance::ProjectAppearance,
    /// Owning board.
    pub board: BoardId,
    /// Item kind.
    pub kind: ItemKind,
    /// Title.
    pub title: ItemTitle,
    /// Markdown description.
    #[serde(default)]
    pub description: Description,
    /// Initial status, or the first backlog status of the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusId>,
    /// Initial position in the status column.
    #[serde(default)]
    pub position: Position,
    /// Initial owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentId>,
    /// Agents following the item at creation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribers: Vec<AgentId>,
    /// Priority.
    #[serde(default)]
    pub priority: Priority,
    /// Estimate in points; the board's scale must accept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<crate::Estimate>,
    /// Due date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<crate::DueDate>,
    /// Labels to apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<LabelRef>,
    /// Create missing label names in the same write.
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_missing: bool,
    /// Links attached to the item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// Free-form fields (at most 32).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub fields: crate::field::ItemFields,
    /// Pull requests implementing a task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<PullRequestRef>,
    /// Client key unique across the board's tasks and projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<ItemKey>,
    /// Project item associated with a task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectId>,
    /// Parent task for task fan-outs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<TaskId>,
    /// Tasks this task depends on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<TaskId>,
    /// How the creator is subscribed; `None` uses the daemon's
    /// `subscription.creator_level` setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_level: Option<crate::item::CreatorLevel>,
}

impl NewItem {
    /// Normalizes set-like fields and validates cross-field constraints.
    pub fn validate(mut self) -> Result<Self, CoreError> {
        self.appearance.validate(self.kind)?;
        if self.kind == ItemKind::Unknown {
            return Err(CoreError::invalid("kind", "must be task or project"));
        }
        if self.kind == ItemKind::Project
            && (self.project.is_some()
                || self.parent.is_some()
                || !self.pull_requests.is_empty()
                || !self.dependencies.is_empty())
        {
            return Err(CoreError::invalid(
                "kind",
                "project items cannot have a project, parent task, pull requests or dependencies",
            ));
        }
        if self.priority == Priority::Unknown {
            return Err(CoreError::invalid("priority", "must be a known priority"));
        }
        if let Some(level) = self.creator_level {
            level.validate("creator_level")?;
        }
        self.subscribers.sort_unstable();
        self.subscribers.dedup();
        if self.subscribers.len() > limits::MAX_SUBSCRIBERS {
            return Err(CoreError::invalid("subscribers", "at most 64 subscribers"));
        }
        if self
            .owner
            .is_some_and(|owner| self.subscribers.contains(&owner))
        {
            return Err(CoreError::invalid(
                "subscribers",
                "the owner cannot also be a subscriber",
            ));
        }
        self.labels = normalize_label_refs(self.labels)?;
        validate_links(&self.links)?;
        crate::field::validate_fields(&self.fields)?;
        self.pull_requests.sort_unstable();
        self.pull_requests.dedup();
        if self.pull_requests.len() > limits::MAX_PULL_REQUESTS {
            return Err(CoreError::invalid(
                "pull_requests",
                "at most 32 pull requests",
            ));
        }
        self.dependencies.sort_unstable();
        self.dependencies.dedup();
        if self.dependencies.len() > limits::MAX_DEPENDENCIES {
            return Err(CoreError::invalid(
                "dependencies",
                "at most 64 dependencies",
            ));
        }
        Ok(self)
    }
}

/// Changes to an item's editable fields. Owner/subscribers/status have dedicated methods.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemPatch {
    /// Changes to a project's display values.
    #[serde(flatten)]
    pub appearance: crate::appearance::ProjectAppearancePatch,
    /// New title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<ItemTitle>,
    /// New markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Description>,
    /// New priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// New estimate, or `Some(None)` to clear it. The board's
    /// scale must accept a new value; clearing is always accepted.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub estimate: Option<Option<crate::Estimate>>,
    /// New due date, or `Some(None)` to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub due: Option<Option<crate::DueDate>>,
    /// Label refs to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_labels: Vec<LabelRef>,
    /// Label refs to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_labels: Vec<LabelRef>,
    /// Create missing label names in the same write.
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_missing: bool,
    /// Links to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_links: Vec<Link>,
    /// Links to remove by kind and target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_links: Vec<Link>,
    /// Fields to add or overwrite.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub set_fields: crate::field::ItemFields,
    /// Field keys to remove (an absent key is ignored).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub unset_fields: std::collections::BTreeSet<crate::field::FieldKey>,
    /// Pull requests to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_pull_requests: Vec<PullRequestRef>,
    /// Pull requests to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_pull_requests: Vec<PullRequestRef>,
    /// Task ids to add as dependencies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_dependencies: Vec<TaskId>,
    /// Task ids to remove from the dependency set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_dependencies: Vec<TaskId>,
    /// New project association, or `Some(None)` to detach.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub project: Option<Option<ProjectId>>,
    /// New parent task, or `Some(None)` to detach.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent: Option<Option<TaskId>>,
}

impl ItemPatch {
    /// Whether no fields or deltas were supplied.
    pub fn is_empty(&self) -> bool {
        self.appearance.is_empty()
            && self.title.is_none()
            && self.description.is_none()
            && self.priority.is_none()
            && self.estimate.is_none()
            && self.due.is_none()
            && self.add_labels.is_empty()
            && self.remove_labels.is_empty()
            && self.add_links.is_empty()
            && self.remove_links.is_empty()
            && self.set_fields.is_empty()
            && self.unset_fields.is_empty()
            && self.add_pull_requests.is_empty()
            && self.remove_pull_requests.is_empty()
            && self.add_dependencies.is_empty()
            && self.remove_dependencies.is_empty()
            && self.project.is_none()
            && self.parent.is_none()
    }

    /// Validates priority and set/list bounds.
    pub fn validate(mut self) -> Result<Self, CoreError> {
        if self.priority == Some(Priority::Unknown) {
            return Err(CoreError::invalid("priority", "must be a known priority"));
        }
        self.add_labels = normalize_label_refs(self.add_labels)?;
        self.remove_labels = normalize_label_refs(self.remove_labels)?;
        validate_links(&self.add_links)?;
        validate_links(&self.remove_links)?;
        crate::field::validate_field_patch(&self.set_fields, &self.unset_fields)?;
        normalize_pull_request_refs(&mut self.add_pull_requests, "add_pull_requests")?;
        normalize_pull_request_refs(&mut self.remove_pull_requests, "remove_pull_requests")?;
        self.add_dependencies.sort_unstable();
        self.add_dependencies.dedup();
        self.remove_dependencies.sort_unstable();
        self.remove_dependencies.dedup();
        if self.add_dependencies.len() > limits::MAX_DEPENDENCIES
            || self.remove_dependencies.len() > limits::MAX_DEPENDENCIES
        {
            return Err(CoreError::invalid(
                "dependencies",
                "at most 64 dependencies",
            ));
        }
        if self
            .add_dependencies
            .iter()
            .any(|dependency| self.remove_dependencies.contains(dependency))
        {
            return Err(CoreError::invalid(
                "dependencies",
                "a dependency cannot be added and removed in the same update",
            ));
        }
        Ok(self)
    }
}

/// Sorts and deduplicates pull-request refs and checks their bound.
pub fn normalize_pull_request_refs(
    references: &mut Vec<PullRequestRef>,
    field: &'static str,
) -> Result<(), CoreError> {
    references.sort_unstable();
    references.dedup();
    if references.len() > limits::MAX_PULL_REQUESTS {
        return Err(CoreError::invalid(field, "at most 32 pull requests"));
    }
    Ok(())
}

/// Validates and normalizes a set of label references.
pub fn normalize_label_refs(mut labels: Vec<LabelRef>) -> Result<Vec<LabelRef>, CoreError> {
    let mut seen = std::collections::HashSet::new();
    labels.retain(|label| {
        let key = match label {
            LabelRef::Id(id) => format!("id:{id}"),
            LabelRef::Name(name) => format!("name:{}", name.fold()),
        };
        seen.insert(key)
    });
    if labels.len() > limits::MAX_LABELS {
        return Err(CoreError::invalid("labels", "at most 32 labels"));
    }
    Ok(labels)
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates take a reference"
)]
fn is_false(value: &bool) -> bool {
    !value
}

/// Optimistic concurrency checks for item mutations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Precondition {
    /// Require the item to have this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Require the item to have this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_status: Option<StatusId>,
    /// Require this owner; an inner `None` requires the item to be unowned.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub if_owner: Option<Option<AgentId>>,
}

/// Target status and position for moving an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveTo {
    /// Destination status.
    pub status: StatusId,
    /// Position in the destination column.
    #[serde(default)]
    pub position: Position,
}

/// Options and optimistic guards for marking a task as a duplicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkDuplicate {
    /// Whether dependencies on the duplicate should move to the canonical.
    #[serde(default)]
    pub repoint_deps: bool,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<StatusMessage>,
    /// Optimistic item guards checked in the same write transaction.
    #[serde(default)]
    pub precondition: Precondition,
}

validated_string!(
    /// Markdown accompanying a status transition, limited to 4 KiB.
    StatusMessage
);

impl StatusMessage {
    /// Parses a status-change message.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        multi_line("message", raw, limits::MAX_STATUS_MESSAGE_BYTES).map(Self)
    }
}

/// Owner and destination for claiming a specific item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimItem {
    /// Agent becoming the owner.
    pub owner: AgentId,
    /// Destination active status; absent selects the first active status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_status: Option<StatusId>,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<StatusMessage>,
    /// Replace a different existing owner when true.
    #[serde(default)]
    pub steal: bool,
    /// Allow claiming an item whose current status is done.
    #[serde(default)]
    pub reopen: bool,
}

/// Which tasks a next-task claim can select.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClaimNextOwner {
    /// Select an unowned task and assign it to this agent.
    Unowned(AgentId),
    /// Select a task already owned by the authenticated caller.
    Mine,
}

/// Filters and ownership mode for atomically claiming the next task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimNext {
    /// Board to claim from.
    pub board: BoardId,
    /// Ownership mode for candidate selection.
    pub owner: ClaimNextOwner,
    /// Eligible source statuses; empty uses queued statuses or the named Backlog fallback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<StatusId>,
    /// Destination active status; absent selects the first active status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_status: Option<StatusId>,
    /// Restrict claims to tasks in this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectId>,
    /// Required labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<LabelId>,
    /// Lowest accepted priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_priority: Option<Priority>,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<StatusMessage>,
    /// Allow a requested done status as a source.
    #[serde(default)]
    pub reopen: bool,
}

impl ClaimNext {
    /// Deduplicates label and source-status filters and checks their bounds.
    pub fn validate(mut self) -> Result<Self, CoreError> {
        self.from.sort_unstable();
        self.from.dedup();
        self.labels.sort_unstable();
        self.labels.dedup();
        if self.labels.len() > limits::MAX_LABELS {
            return Err(CoreError::invalid("labels", "at most 32 labels"));
        }
        if self.min_priority == Some(Priority::Unknown) {
            return Err(CoreError::invalid(
                "min_priority",
                "must be a known priority",
            ));
        }
        Ok(self)
    }
}

/// Optional destination and message when releasing an item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseItem {
    /// Optional destination status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_status: Option<StatusId>,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<StatusMessage>,
    /// Release an item owned by another agent when true.
    #[serde(default)]
    pub steal: bool,
}

/// Owner assignment input; absence clears the owner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOwner {
    /// New owner, or none to clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentId>,
    /// Replace or clear another agent's ownership when true.
    #[serde(default)]
    pub steal: bool,
    /// Optional explanation stored on the owner-change event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<StatusMessage>,
}

/// Subscriber ids to add to an item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSubscribers {
    /// Agents to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentId>,
    /// Level for new subscriptions, or an existing subscription when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<SubscriptionLevel>,
}

impl AddSubscribers {
    /// Sorts and deduplicates agent ids and enforces the subscriber bound.
    pub fn validate(mut self) -> Result<Self, CoreError> {
        if self.level == Some(SubscriptionLevel::Unknown) {
            return Err(CoreError::invalid("level", "must be all, status or none"));
        }
        self.agents.sort_unstable();
        self.agents.dedup();
        if self.agents.len() > limits::MAX_SUBSCRIBERS {
            return Err(CoreError::invalid("subscribers", "at most 64 subscribers"));
        }
        Ok(self)
    }
}

/// Changes the notification level for an existing subscriber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSubscriptionLevel {
    /// Agent whose subscription changes.
    pub agent: AgentId,
    /// New notification level.
    pub level: SubscriptionLevel,
}

/// Sets or replaces the agent and question an item is waiting on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetWaiting {
    /// Active agent who is expected to respond.
    pub agent: AgentId,
    /// Question sent to that agent.
    pub question: WaitingQuestion,
    /// Structured question group; absent for a legacy plain wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<WaitQuestion>>,
}

impl SetWaiting {
    /// Validates structured questions and replaces the legacy text with their rendering.
    pub fn validate(mut self) -> Result<Self, CoreError> {
        if let Some(questions) = self.questions.take() {
            let (questions, rendered) = render_wait_questions(questions)?;
            self.questions = Some(questions);
            self.question = rendered;
        }
        Ok(self)
    }
}

/// A structured submission for the current wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerWait {
    /// ID of the recipient's active or eligible ended wait; required by the store.
    /// Optional in the serialized shape for protocol compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<crate::WaitId>,
    /// One answer for each question in the wait group.
    pub answers: Vec<WaitAnswer>,
}

impl SetSubscriptionLevel {
    /// Validates the requested level.
    pub fn validate(self) -> Result<Self, CoreError> {
        if self.level == SubscriptionLevel::Unknown {
            return Err(CoreError::invalid("level", "must be all, status or none"));
        }
        Ok(self)
    }
}

/// Subscriber ids to remove from an item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveSubscribers {
    /// Agents to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentId>,
}

impl RemoveSubscribers {
    /// Sorts and deduplicates agent ids and enforces the subscriber bound.
    pub fn validate(mut self) -> Result<Self, CoreError> {
        self.agents.sort_unstable();
        self.agents.dedup();
        if self.agents.len() > limits::MAX_SUBSCRIBERS {
            return Err(CoreError::invalid("subscribers", "at most 64 subscribers"));
        }
        Ok(self)
    }
}

/// An item list filtered by its board, kind and optional item attributes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemQuery {
    /// Board whose items are listed.
    pub board: BoardId,
    /// Item kind to list.
    pub kind: ItemKind,
    /// Optional status filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusId>,
    /// Optional ownership filter.
    #[serde(default)]
    pub owner: OwnerFilter,
    /// Only items this agent subscribes to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber: Option<AgentId>,
    /// Only tasks associated with this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectId>,
    /// Item must carry this label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<LabelRef>,
    /// Only child tasks of this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<TaskId>,
    /// Filter by whether the task has an open dependency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<bool>,
    /// Only tasks carrying this exact pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestRef>,
    /// Only tasks in this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoRef>,
    /// Only owned items whose activity is older than this timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_before: Option<Timestamp>,
    /// Only items whose owner agent is in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_state: Option<AgentState>,
    /// Result ordering.
    #[serde(default, skip_serializing_if = "is_rank_sort")]
    pub sort: ItemSort,
    /// Item must carry every one of these exact fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<crate::field::FieldFilter>,
}

impl ItemQuery {
    /// Validates query kind and task-only filters.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.fields.len() > limits::MAX_FIELD_FILTERS {
            return Err(CoreError::invalid("field", "at most 8 field filters"));
        }
        if self.kind == ItemKind::Unknown {
            return Err(CoreError::invalid("kind", "must be task or project"));
        }
        if self.owner_state == Some(AgentState::Unknown) {
            return Err(CoreError::invalid(
                "owner_state",
                "must be active or disabled",
            ));
        }
        if self.sort == ItemSort::Waiting {
            return Err(CoreError::invalid(
                "sort",
                "waiting sort requires find_items with waiting_on",
            ));
        }
        if self.kind == ItemKind::Project
            && (self.project.is_some()
                || self.parent.is_some()
                || self.pull_request.is_some()
                || self.repo.is_some()
                || self.blocked.is_some())
        {
            return Err(CoreError::invalid(
                "kind",
                "project items cannot be filtered by project, parent, pull request or blocked state",
            ));
        }
        Ok(())
    }
}

/// An item label-list filter with validated refs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelQuery {
    /// Board whose label catalog is queried.
    pub board: BoardId,
    /// Optional accepted item kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<LabelAppliesTo>,
}

pub(crate) mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[expect(
        clippy::option_option,
        clippy::ref_option,
        reason = "serde distinguishes absent, clear, and set patch values"
    )]
    pub(crate) fn serialize<T, S>(
        value: &Option<Option<T>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: Serializer,
    {
        value.serialize(serializer)
    }

    #[expect(
        clippy::option_option,
        reason = "serde distinguishes absent, clear, and set patch values"
    )]
    pub(crate) fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_item(kind: ItemKind) -> NewItem {
        NewItem {
            appearance: crate::appearance::ProjectAppearance::default(),
            estimate: None,
            due: None,
            creator_level: None,
            board: BoardId::new(),
            kind,
            title: ItemTitle::parse("A work item").unwrap(),
            description: Description::empty(),
            status: None,
            position: Position::Bottom,
            owner: None,
            subscribers: Vec::new(),
            priority: Priority::None,
            labels: Vec::new(),
            create_missing: false,
            links: Vec::new(),
            fields: crate::field::ItemFields::new(),
            pull_requests: Vec::new(),
            key: None,
            project: None,
            parent: None,
            dependencies: Vec::new(),
        }
    }

    #[test]
    fn new_item_checks_kind_subscribers_and_normalizes_labels() {
        let owner = AgentId::new();
        let mut item = new_item(ItemKind::Task);
        item.owner = Some(owner);
        item.subscribers = vec![AgentId::new(), owner, AgentId::new()];
        assert!(item.clone().validate().is_err());

        item.subscribers = vec![owner, owner];
        assert!(item.validate().is_err());

        let mut project = new_item(ItemKind::Project);
        project.parent = Some(TaskId::new());
        assert!(project.validate().is_err());
    }

    #[test]
    fn new_item_normalizes_and_bounds_pull_request_references() {
        let first: PullRequestRef = "OWNER/Repo#002".parse().unwrap();
        let duplicate: PullRequestRef = "owner/repo#2".parse().unwrap();
        let second: PullRequestRef = "owner/repo#1".parse().unwrap();
        let mut item = new_item(ItemKind::Task);
        item.pull_requests = vec![first, duplicate, second];
        let item = item.validate().unwrap();
        assert_eq!(
            item.pull_requests
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["owner/repo#1", "owner/repo#2"]
        );

        let mut project = new_item(ItemKind::Project);
        project.pull_requests = vec!["owner/repo#1".parse().unwrap()];
        assert!(project.validate().is_err());

        let mut too_many = new_item(ItemKind::Task);
        too_many.pull_requests = (1..=limits::MAX_PULL_REQUESTS + 1)
            .map(|number| format!("owner/repo#{number}").parse().unwrap())
            .collect();
        assert!(too_many.validate().is_err());
    }

    #[test]
    fn item_patch_normalizes_and_bounds_pull_request_deltas() {
        let duplicate: PullRequestRef = "OWNER/Repo#2".parse().unwrap();
        let patch = ItemPatch {
            add_pull_requests: vec![
                duplicate,
                "owner/repo#1".parse().unwrap(),
                "owner/repo#2".parse().unwrap(),
            ],
            remove_pull_requests: vec!["owner/other#7".parse().unwrap()],
            ..ItemPatch::default()
        }
        .validate()
        .unwrap();
        assert!(!patch.is_empty());
        assert_eq!(patch.add_pull_requests.len(), 2);
        assert_eq!(patch.add_pull_requests[0].number(), 1);
        assert_eq!(patch.add_pull_requests[1].number(), 2);

        let too_many = ItemPatch {
            add_pull_requests: (1..=limits::MAX_PULL_REQUESTS + 1)
                .map(|number| format!("owner/repo#{number}").parse().unwrap())
                .collect(),
            ..ItemPatch::default()
        };
        assert!(too_many.validate().is_err());
    }

    #[test]
    fn item_query_rejects_pull_request_filters_for_projects() {
        let query = ItemQuery {
            board: BoardId::new(),
            kind: ItemKind::Project,
            status: None,
            owner: OwnerFilter::Any,
            subscriber: None,
            project: None,
            label: None,
            parent: None,
            blocked: None,
            pull_request: None,
            repo: Some("owner/repo".parse().unwrap()),
            active_before: None,
            owner_state: None,
            sort: ItemSort::Rank,
            fields: Vec::new(),
        };
        assert!(query.validate().is_err());
    }

    #[test]
    fn patch_clear_fields_and_status_message_limits_round_trip() {
        let patch: ItemPatch =
            serde_json::from_value(serde_json::json!({"project":null,"parent":null})).unwrap();
        assert_eq!(patch.project, Some(None));
        assert_eq!(patch.parent, Some(None));
        assert_eq!(
            serde_json::to_value(&patch).unwrap(),
            serde_json::json!({"project":null,"parent":null})
        );
        assert!(StatusMessage::parse(&"x".repeat(4 * 1024)).is_ok());
        assert!(StatusMessage::parse(&"x".repeat(4 * 1024 + 1)).is_err());
    }

    #[test]
    fn owner_filter_is_tagged_on_the_wire() {
        let owner = AgentId::new();
        assert_eq!(
            serde_json::to_value(OwnerFilter::Is(owner)).unwrap(),
            serde_json::json!({"is": owner.to_string()})
        );
    }
}
