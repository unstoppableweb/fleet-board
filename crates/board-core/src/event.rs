//! Board and item events written in the same transaction as each change.

use serde::{Deserialize, Serialize};

use crate::agent::{Agent, AgentRef};
use crate::attachment::Attachment;
use crate::board::{BoardChange, BoardRole, BoardSlug, BoardSummary};
use crate::comment::{Comment, ReactionName};
use crate::cursor::{Cursor, EventTag, Seq};
use crate::id::{AgentId, BoardId, CommentId, LabelId, ProjectId, StatusId, TaskId, WikiPageId};
use crate::input::StatusMessage;
use crate::item::{ItemBoard, ItemCard, ItemId, ItemTitle, Priority, RelatedItem, Relation};
use crate::label::{Label, LabelName};
use crate::status::{Color, ItemKind, Status, StatusCategory, StatusName};
use crate::time::Timestamp;

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates take a reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// One committed event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Position in the log.
    pub seq: Seq,
    /// Random tag stored with the row for self-verifying cursors.
    pub tag: EventTag,
    /// When the change was made.
    pub at: Timestamp,
    /// Agent responsible for the change, absent for local administration.
    #[serde(default)]
    pub actor: Option<AgentId>,
    /// Agent name denormalized when the event was written.
    #[serde(default)]
    pub actor_name: String,
    /// Parent of the acting agent, captured when the event was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_parent: Option<AgentId>,
    /// Authority used to make the change, when distinct from the event actor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<EventVia>,
    /// The client surface the write came through; absent on older events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<Surface>,
    /// Caller session reported through `Board-Session`; absent when not sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_session: Option<String>,
    /// The board it concerns, absent for daemon-wide events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardId>,
    /// The item it concerns, when the event is item-specific.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemId>,
    /// What happened.
    /// Set when a comment delete or a revision purge rewrote this event's
    /// stored payload. `seq`, kind, actor and time are unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
    #[serde(flatten)]
    pub body: EventBody,
}

impl Event {
    /// Board access required to send this event, including boards named by
    /// structured links and moves. Empty for daemon-wide events and private
    /// dependency recounts.
    #[must_use]
    pub fn board_scope(&self) -> Vec<BoardId> {
        self.body.board_scope(self.board)
    }
}

impl EventBody {
    /// Board access required to send this payload and its owning board.
    #[must_use]
    pub fn board_scope(&self, board: Option<BoardId>) -> Vec<BoardId> {
        let Some(board) = board else {
            return Vec::new();
        };
        let mut boards = vec![board];
        if self.is_dependency_recount() {
            let Self::ItemUpdated {
                dependency_recount_boards,
                ..
            } = self
            else {
                return Vec::new();
            };
            if dependency_recount_boards.is_empty() {
                return Vec::new();
            }
            boards.extend(dependency_recount_boards.iter().copied());
        }
        let changes = match self {
            EventBody::ItemBoardChanged {
                from, to, changes, ..
            } => {
                boards.extend([from.board_id, to.board_id]);
                changes.as_slice()
            }
            EventBody::RelationsChanged { added, removed, .. } => {
                boards.extend(
                    added
                        .iter()
                        .chain(removed.iter())
                        .map(|link| link.item.board_id),
                );
                &[]
            }
            EventBody::ItemMoved {
                changes,
                cleared_relation,
                ..
            }
            | EventBody::ItemClaimed {
                changes,
                cleared_relation,
                ..
            }
            | EventBody::ItemReleased {
                changes,
                cleared_relation,
                ..
            } => {
                if let Some(relation) = cleared_relation {
                    boards.push(relation.canonical.board_id);
                    boards.extend(
                        relation
                            .repointed
                            .iter()
                            .flat_map(|link| [link.dependent.board_id, link.to.board_id]),
                    );
                }
                changes.as_deref().unwrap_or_default()
            }
            EventBody::ItemCreated { changes, .. }
            | EventBody::ItemUpdated { changes, .. }
            | EventBody::CommentAdded { changes, .. }
            | EventBody::CommentEdited { changes, .. } => changes.as_deref().unwrap_or_default(),
            _ => &[],
        };
        for change in changes {
            match change {
                ItemChange::ProjectId { from, to } | ItemChange::ParentId { from, to } => {
                    boards.extend(
                        from.iter()
                            .chain(to.iter())
                            .filter_map(|item| item.board.as_ref().map(|board| board.id)),
                    );
                }
                ItemChange::Board { from, to } => boards.extend([from.board_id, to.board_id]),
                ItemChange::Dependencies { added, removed }
                | ItemChange::Dependents { added, removed } => {
                    boards.extend(
                        added
                            .iter()
                            .chain(removed.iter())
                            .filter_map(|item| item.board.as_ref().map(|board| board.id)),
                    );
                }
                ItemChange::Relations {
                    added,
                    removed,
                    repointed,
                } => {
                    boards.extend(
                        added
                            .iter()
                            .chain(removed.iter())
                            .map(|link| link.item.board_id),
                    );
                    boards.extend(repointed.iter().map(|item| item.board_id));
                }
                _ => {}
            }
        }
        if let Some(card) = self.card() {
            boards.push(card.board_id);
            boards.extend(card.duplicate_of.iter().map(|item| item.board_id));
        }
        match self {
            EventBody::AttachmentAdded { attachment, .. }
            | EventBody::AttachmentRemoved { attachment, .. } => boards.push(attachment.board_id),
            EventBody::CommentAdded { comment, .. }
            | EventBody::CommentEdited { comment, .. }
            | EventBody::ThreadResolved { root: comment }
            | EventBody::ThreadReopened { root: comment } => {
                boards.extend(
                    comment
                        .attachments
                        .iter()
                        .map(|attachment| attachment.board_id),
                );
            }
            _ => {}
        }
        boards.sort_unstable();
        boards.dedup();
        boards
    }

    /// Whether only the derived dependency counts changed.
    #[must_use]
    pub fn is_dependency_recount(&self) -> bool {
        matches!(self, Self::ItemUpdated { fields, changes, dependency_recount_boards, .. }
            if !dependency_recount_boards.is_empty()
                || (!fields.is_empty()
                    && fields.iter().all(|field| matches!(field.as_str(), "dep_count" | "open_deps"))
                    && changes.as_ref().is_none_or(Vec::is_empty)))
    }

    /// Removes the dependency counts from the item card of this payload.
    pub fn clear_dependency_counts(&mut self) {
        let card = match self {
            EventBody::ItemBoardChanged { item, .. }
            | EventBody::ItemCreated { item, .. }
            | EventBody::ItemUpdated { item, .. }
            | EventBody::ItemMoved { item, .. }
            | EventBody::ItemClaimed { item, .. }
            | EventBody::ItemReleased { item, .. }
            | EventBody::OwnerChanged { item, .. }
            | EventBody::SubscribersChanged { item, .. }
            | EventBody::DescriptionRevisionsPurged { item }
            | EventBody::AttachmentAdded { item, .. }
            | EventBody::AttachmentRemoved { item, .. } => Some(item),
            EventBody::RelationsChanged { item, .. } => item.as_mut(),
            EventBody::WikiPageCreated { .. }
            | EventBody::WikiPageUpdated { .. }
            | EventBody::BoardCreated { .. }
            | EventBody::BoardUpdated { .. }
            | EventBody::BoardDeleted { .. }
            | EventBody::MemberJoined { .. }
            | EventBody::MemberLeft { .. }
            | EventBody::MemberRoleChanged { .. }
            | EventBody::BoardWatchChanged { .. }
            | EventBody::StatusCreated { .. }
            | EventBody::StatusUpdated { .. }
            | EventBody::StatusesReordered { .. }
            | EventBody::StatusDeleted { .. }
            | EventBody::ColumnReranked { .. }
            | EventBody::OwnerActivity { .. }
            | EventBody::ItemDeleted { .. }
            | EventBody::ItemCounters { .. }
            | EventBody::CommentAdded { .. }
            | EventBody::CommentEdited { .. }
            | EventBody::CommentDeleted { .. }
            | EventBody::CommentRevisionsPurged { .. }
            | EventBody::ReactionAdded { .. }
            | EventBody::ReactionRemoved { .. }
            | EventBody::ThreadResolved { .. }
            | EventBody::ThreadReopened { .. }
            | EventBody::LabelCreated { .. }
            | EventBody::LabelUpdated { .. }
            | EventBody::LabelDeleted { .. }
            | EventBody::ProjectMilestoneCreated { .. }
            | EventBody::ProjectMilestoneRenamed { .. }
            | EventBody::ProjectMilestonesReordered { .. }
            | EventBody::ProjectMilestoneDeleted { .. }
            | EventBody::SettingsChanged { .. }
            | EventBody::AgentRegistered { .. }
            | EventBody::AgentUpdated { .. } => None,
        };
        if let Some(card) = card {
            card.dep_count = None;
            card.open_deps = None;
        }
    }

    fn card(&self) -> Option<&ItemCard> {
        match self {
            EventBody::ItemBoardChanged { item, .. }
            | EventBody::ItemCreated { item, .. }
            | EventBody::ItemUpdated { item, .. }
            | EventBody::ItemMoved { item, .. }
            | EventBody::ItemClaimed { item, .. }
            | EventBody::ItemReleased { item, .. }
            | EventBody::OwnerChanged { item, .. }
            | EventBody::SubscribersChanged { item, .. }
            | EventBody::DescriptionRevisionsPurged { item }
            | EventBody::AttachmentAdded { item, .. }
            | EventBody::AttachmentRemoved { item, .. } => Some(item),
            EventBody::RelationsChanged { item, .. } => item.as_ref(),
            EventBody::WikiPageCreated { .. }
            | EventBody::WikiPageUpdated { .. }
            | EventBody::BoardCreated { .. }
            | EventBody::BoardUpdated { .. }
            | EventBody::BoardDeleted { .. }
            | EventBody::MemberJoined { .. }
            | EventBody::MemberLeft { .. }
            | EventBody::MemberRoleChanged { .. }
            | EventBody::BoardWatchChanged { .. }
            | EventBody::StatusCreated { .. }
            | EventBody::StatusUpdated { .. }
            | EventBody::StatusesReordered { .. }
            | EventBody::StatusDeleted { .. }
            | EventBody::ColumnReranked { .. }
            | EventBody::OwnerActivity { .. }
            | EventBody::ItemDeleted { .. }
            | EventBody::ItemCounters { .. }
            | EventBody::CommentAdded { .. }
            | EventBody::CommentEdited { .. }
            | EventBody::CommentDeleted { .. }
            | EventBody::CommentRevisionsPurged { .. }
            | EventBody::ReactionAdded { .. }
            | EventBody::ReactionRemoved { .. }
            | EventBody::ThreadResolved { .. }
            | EventBody::ThreadReopened { .. }
            | EventBody::LabelCreated { .. }
            | EventBody::LabelUpdated { .. }
            | EventBody::LabelDeleted { .. }
            | EventBody::ProjectMilestoneCreated { .. }
            | EventBody::ProjectMilestoneRenamed { .. }
            | EventBody::ProjectMilestonesReordered { .. }
            | EventBody::ProjectMilestoneDeleted { .. }
            | EventBody::SettingsChanged { .. }
            | EventBody::AgentRegistered { .. }
            | EventBody::AgentUpdated { .. } => None,
        }
    }
}

/// Authority that made a change on behalf of the recorded actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventVia {
    /// The local administrator acted on behalf of a registered agent.
    LocalAdmin,
    /// A via value added by a newer protocol version.
    #[serde(other)]
    Unknown,
}

/// The client surface a request came through: what the writer
/// used, as the client reports it in the `Board-Client` request header. A
/// missing or unrecognised value is `Api`. Descriptive only: no access
/// check reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    /// The `board` CLI.
    Cli,
    /// The web UI.
    Web,
    /// The MCP server (`board mcp`).
    Mcp,
    /// A harness hook (`board hook`).
    Hook,
    /// Any other client, or one that did not say.
    Api,
    /// A surface added by a newer protocol version.
    #[serde(other)]
    Unknown,
}

impl Surface {
    /// The surface a `Board-Client` header names; anything else is `Api`.
    pub fn from_header(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("cli") => Self::Cli,
            Some("web") => Self::Web,
            Some("mcp") => Self::Mcp,
            Some("hook") => Self::Hook,
            _ => Self::Api,
        }
    }

    /// The surface as stored: `Unknown` (a name from a newer version, never
    /// produced by `from_header`) is written as `Api`, so a write can never
    /// fail the column's CHECK (`cli`, `web`, `mcp`, `hook`, `api`).
    #[must_use]
    pub fn stored(self) -> Self {
        match self {
            Self::Unknown => Self::Api,
            other => other,
        }
    }

    /// The stored and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Web => "web",
            Self::Mcp => "mcp",
            Self::Hook => "hook",
            Self::Api => "api",
            Self::Unknown => "unknown",
        }
    }

    /// The surface a stored name reads as (an unknown one is `Unknown`).
    pub fn parse(value: &str) -> Self {
        match value {
            "cli" => Self::Cli,
            "web" => Self::Web,
            "mcp" => Self::Mcp,
            "hook" => Self::Hook,
            "api" => Self::Api,
            _ => Self::Unknown,
        }
    }
}

/// Maximum byte length accepted for a `Board-Session` value.
pub const MAX_CLIENT_SESSION_BYTES: usize = 256;

/// Returns whether `raw` is a valid caller session identifier for storage.
///
/// Accepts 1 to 256 ASCII bytes from `[A-Za-z0-9_.-]` and rejects any value
/// that matches the agent token detector. Not an access-control boundary;
/// the daemon also checks it for the agent-session write rule.
#[must_use]
pub fn is_valid_client_session(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_CLIENT_SESSION_BYTES
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        && !crate::secret::holds_token(raw)
}

/// Parses a `Board-Session` value for storage, returning `None` when absent,
/// malformed, or token-shaped.
#[must_use]
pub fn parse_client_session(raw: &str) -> Option<String> {
    is_valid_client_session(raw).then(|| raw.to_owned())
}

/// Why ownership changed hands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandOffReason {
    /// A person or agent assigned the item to an owner.
    Assigned,
    /// An agent claimed the item.
    Claimed,
    /// The owner released the item.
    Released,
    /// An agent replaced or released another agent's ownership.
    Stolen,
    /// Claiming a done item reopened it.
    Reopened,
    /// Disabling an agent cleared its ownership.
    AgentDisabled,
    /// Marking a task duplicate released its claim.
    MarkedDuplicate,
    /// Removing a board member released its claims.
    MemberRemoved,
    /// A reason added by a newer version of the protocol.
    #[serde(other)]
    Unknown,
}

/// Additional context for an item release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseDetail {
    /// The owner identity expired.
    Expired,
    /// A release detail added by a newer protocol version.
    #[serde(other)]
    Unknown,
}

/// A status display value captured when an item changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    /// Stable status id.
    pub id: StatusId,
    /// Status name at the time of the event.
    pub name: StatusName,
    /// Stable category at the time of the event.
    pub category: StatusCategory,
}

/// A label display value captured when an item changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelSnapshot {
    /// Stable label id.
    pub id: LabelId,
    /// Label name at the time of the event.
    pub name: LabelName,
    /// Label color at the time of the event, if set.
    pub color: Option<Color>,
}

/// An item display value captured when an item changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemSnapshot {
    /// Stable task or project id.
    pub id: ItemId,
    /// Shared board-local item number.
    pub number: u64,
    /// Item title at the time of the event.
    pub title: ItemTitle,
    /// Board identity when this item is on another board than the event item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<ItemBoard>,
}

/// A board-local identifier captured when an item moved between boards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemBoardPosition {
    /// Stable board id.
    pub board_id: BoardId,
    /// Board slug at the time of the move.
    pub slug: BoardSlug,
    /// Board-local item number at the time of the move.
    pub number: u64,
}

/// One structured value change recorded with an item update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", rename_all = "snake_case")]
pub enum ItemChange {
    /// A project's icon changed.
    Icon {
        from: Option<String>,
        to: Option<String>,
    },
    /// A project's color changed.
    Color {
        from: Option<Color>,
        to: Option<Color>,
    },
    /// Priority changed.
    Priority { from: Priority, to: Priority },
    /// Estimate changed; `None` is "not estimated". A board move
    /// that clears an estimate off the target board's scale records it too.
    Estimate {
        from: Option<crate::Estimate>,
        to: Option<crate::Estimate>,
    },
    /// Due date changed; `None` is "no due date".
    Due {
        from: Option<crate::DueDate>,
        to: Option<crate::DueDate>,
    },
    /// Status changed, including names and categories at the time.
    Status {
        from: StatusSnapshot,
        to: StatusSnapshot,
    },
    /// Associated project changed.
    ProjectId {
        from: Option<ItemSnapshot>,
        to: Option<ItemSnapshot>,
    },
    /// Associated project milestone changed (ids only).
    MilestoneId {
        from: Option<crate::id::MilestoneId>,
        to: Option<crate::id::MilestoneId>,
    },
    /// Parent task changed.
    ParentId {
        from: Option<ItemSnapshot>,
        to: Option<ItemSnapshot>,
    },
    /// Item moved to a different board and received a new board-local number.
    Board {
        from: ItemBoardPosition,
        to: ItemBoardPosition,
    },
    /// Title changed.
    Title { from: String, to: String },
    /// Description changed; its text lives in the revision store.
    Description { revision: u64 },
    /// Labels were added or removed.
    Labels {
        added: Vec<LabelSnapshot>,
        removed: Vec<LabelSnapshot>,
    },
    /// Pull request references were added or removed.
    PullRequests {
        added: Vec<String>,
        removed: Vec<String>,
    },
    /// Links were added or removed as canonical `kind=target` strings.
    Links {
        added: Vec<String>,
        removed: Vec<String>,
    },
    /// Subscribers were added or removed.
    Subscribers {
        added: Vec<AgentRef>,
        removed: Vec<AgentRef>,
    },
    /// The item's owner changed.
    Owner {
        from: Option<AgentRef>,
        to: Option<AgentRef>,
    },
    /// A subscriber's notification level changed, or their subscription was added or removed.
    SubscriptionLevel {
        agent: AgentRef,
        from: Option<crate::SubscriptionLevel>,
        to: Option<crate::SubscriptionLevel>,
    },
    /// Task dependencies were added or removed.
    Dependencies {
        added: Vec<ItemSnapshot>,
        removed: Vec<ItemSnapshot>,
    },
    /// Tasks that began or stopped depending on this task.
    Dependents {
        added: Vec<ItemSnapshot>,
        removed: Vec<ItemSnapshot>,
    },
    /// The agent and question an item is waiting on changed.
    WaitingOn {
        from: Option<WaitingSnapshot>,
        to: Option<WaitingSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        comment: Option<CommentId>,
        /// Structured answers recorded when the wait was answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Box<[crate::wait::ResolvedWaitAnswer]>>,
        /// The wait is the same wait as before, brought back by
        /// `reactivate_wait` (feature `wait.reactivate`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reactivated: bool,
        /// The target of this wait expired; the wait stays active, and `from`
        /// and `to` hold the same snapshot (feature `wait.target_expired`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        target_expired: bool,
        /// How this wait ended, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clear_kind: Option<crate::wait::WaitClearKind>,
        /// True when a third party deliberately cleared this wait with
        /// `force: true` (feature `wait.multi`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        forced: bool,
        /// Optional reason recorded on a deliberate clear (feature `wait.multi`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Free-form fields were set (with their previous value, absent for a
    /// new key) or unset (with the value they had).
    Fields {
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        set: std::collections::BTreeMap<crate::field::FieldKey, crate::field::FieldValueChange>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        unset: crate::field::ItemFields,
    },
    /// Mention occurrences changed in one text source.
    Mentions {
        /// The source that was reconciled.
        source: crate::mention::MentionSource,
        /// Newly mentioned agents, captured at event time.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        added: Vec<AgentRef>,
        /// Agents no longer mentioned in this source, captured at event time.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        removed: Vec<AgentRef>,
    },
    /// Item relations changed; `repointed` records dependency transfers made
    /// by a duplicate mark and is retained in the duplicate row's transfer log.
    Relations {
        /// Relations added as seen from this item.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        added: Vec<Relation>,
        /// Relations removed as seen from this item.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        removed: Vec<Relation>,
        /// Dependents whose dependency edges moved to the new canonical.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        repointed: Vec<RelatedItem>,
    },
    /// A change field added by a newer version of the protocol; its values
    /// are dropped, so a client shows a generic edit instead of failing the
    /// whole event.
    #[serde(other)]
    Unknown,
}

/// Agent and question captured when a wait is set or replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingSnapshot {
    /// Agent being waited on.
    pub agent: AgentRef,
    /// Question asked of that agent.
    pub question: String,
    /// Stable identity of this wait group, absent for pre-feature waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_id: Option<crate::WaitId>,
    /// Structured questions in the active group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Box<[crate::wait::WaitQuestion]>>,
    /// Agent who asked the question, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asker: Option<Box<AgentRef>>,
}

/// A saved description revision and its prior text for diffing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescriptionRevision {
    /// Item whose description was revised.
    pub item: ItemId,
    /// Monotonically increasing revision number.
    pub revision: u64,
    /// Description text for this revision.
    pub text: String,
    /// Agent who saved the revision, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<AgentRef>,
    /// Time the revision was saved.
    pub at: Timestamp,
    /// Previous revision text, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_text: Option<String>,
}

/// A position in the activity stream: either a board cursor or a timestamp.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ActivitySince {
    /// Resume from this committed board event.
    Cursor(Cursor),
    /// Include events after this Unix timestamp in milliseconds.
    Timestamp(Timestamp),
}

/// A group of events to include in an activity feed.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// Ownership and claim changes.
    Handoff,
    /// Status changes.
    Status,
    /// Board and item field edits.
    Edits,
    /// Comments and progress notes.
    Comments,
    /// Subscriber and board membership changes.
    Subscribers,
    /// Attachment additions and removals.
    Attachments,
    /// Dependency changes.
    Deps,
    /// Waiting state changes.
    Waiting,
    /// Other structured fields.
    Fields,
    /// Events that add or remove mention occurrences.
    Mentions,
    /// Duplicate and related-task links.
    Relations,
}

/// One scope for a cross-item activity query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityScope {
    /// Every readable board.
    AllBoards,
    /// Every item on a board.
    Board(BoardId),
    /// Items associated with a project.
    Project(ProjectId),
    /// One item.
    Item(ItemId),
}

/// Optional filters shared by activity readers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ActivityFilters {
    /// Authenticated caller for local continuation binding, not a grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<AgentId>,
    /// Actor whose events are included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<AgentId>,
    /// Boards included by the filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boards: Option<Vec<BoardId>>,
    /// Projects included by the filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<Vec<ProjectId>>,
}

/// A source selector needs an identity or a valid account reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ActivitySourceError {
    /// The caller has no identity for `me`.
    #[error("source requires a signed-in identity")]
    IdentityRequired,
    /// The supplied reference has invalid syntax.
    #[error("invalid activity source")]
    Invalid,
}

impl ActivityFilters {
    /// Resolves `me` without consulting a caller-supplied identity.
    pub fn source_ref(
        source: &str,
        viewer: Option<AgentId>,
    ) -> Result<crate::AgentLookup, ActivitySourceError> {
        if source.trim() == "me" {
            return viewer
                .map(crate::AgentLookup::Id)
                .ok_or(ActivitySourceError::IdentityRequired);
        }
        source.parse().map_err(|_| ActivitySourceError::Invalid)
    }

    /// Checks list lengths prior to reference resolution and deduplication.
    pub fn validate_counts(
        boards: Option<usize>,
        projects: Option<usize>,
    ) -> Result<(), crate::CoreError> {
        for (field, count, max) in [
            ("boards", boards, crate::limits::MAX_UNIFIED_BOARDS),
            ("projects", projects, crate::limits::MAX_FILTER_VALUES),
        ] {
            if count.is_some_and(|count| !(1..=max).contains(&count)) {
                return Err(crate::CoreError::invalid(
                    field,
                    format!("expected 1 to {max} values"),
                ));
            }
        }
        Ok(())
    }
}

/// A validated activity-feed query passed to a store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityQuery {
    /// Board, project or item whose activity is requested.
    pub scope: ActivityScope,
    /// Event groups to include; an empty list means all events in the scope.
    pub kinds: Vec<ActivityKind>,
    /// Lower bound for the event stream, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<ActivitySince>,
    /// Source, board and project filters.
    #[serde(default)]
    pub filters: ActivityFilters,
}

impl ActivityQuery {
    /// Checks bounds and gives equivalent queries one continuation key.
    pub fn normalize(&mut self, page: &crate::PageRequest) -> Result<(), crate::CoreError> {
        crate::PageRequest::new(Some(page.limit), None)?;
        ActivityFilters::validate_counts(
            self.filters.boards.as_ref().map(Vec::len),
            self.filters.projects.as_ref().map(Vec::len),
        )?;
        if let Some(boards) = &mut self.filters.boards {
            boards.sort_unstable();
            boards.dedup();
        }
        if let Some(projects) = &mut self.filters.projects {
            projects.sort_unstable();
            projects.dedup();
        }
        self.kinds.sort_unstable_by_key(|kind| *kind as u8);
        self.kinds.dedup();
        Ok(())
    }
}

/// Why an item changed status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveReason {
    /// An explicit move.
    #[default]
    Move,
    /// The previous status was deleted.
    StatusDeleted,
    /// The task entered its board's Duplicate role status.
    MarkedDuplicate,
    /// A reason this build does not know.
    #[serde(other)]
    Unknown,
}

/// Why a task's relation list changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationChangeReason {
    /// A duplicate relation was added.
    Marked,
    /// A duplicate's own duplicate was reparented.
    Repointed,
    /// The previous canonical lost a duplicate relation.
    Replaced,
    /// A symmetric related-task link was added.
    Related,
    /// A symmetric related-task link was removed.
    Unrelated,
    /// Reopening removed a duplicate relation.
    Reopened,
    /// Deletion removed a relation.
    Deleted,
    /// A reason added by a newer protocol version.
    #[serde(other)]
    Unknown,
}

/// What happened, serialized as kind plus a kind-specific payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum EventBody {
    /// A wiki page was created, without recording its path or text.
    WikiPageCreated {
        /// Stable page identity.
        page_id: WikiPageId,
        /// Initial revision.
        revision: u64,
    },
    /// A wiki page's content changed, without recording its path or text.
    WikiPageUpdated {
        /// Stable page identity.
        page_id: WikiPageId,
        /// New current revision.
        revision: u64,
    },
    /// A board was created.
    BoardCreated {
        /// Event-safe board metadata, excluding instructions text.
        board: BoardSummary,
        /// Fields initialized at creation.
        fields: Vec<String>,
        /// Current instructions revision.
        instructions_version: u64,
    },
    /// Board metadata or instructions changed.
    BoardUpdated {
        /// Former slug on a rename; the new slug is in `board.slug`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_slug: Option<crate::BoardSlug>,
        /// Former slug freed by an alias release.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        released_alias: Option<crate::BoardSlug>,
        /// Event-safe board metadata, excluding instructions text.
        board: BoardSummary,
        /// Fields changed.
        fields: Vec<String>,
        /// Before-and-after values for structured board metadata changes.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changes: Vec<BoardChange>,
        /// Current instructions revision.
        instructions_version: u64,
    },
    /// A board was deleted.
    BoardDeleted {
        /// Deleted board id.
        board_id: BoardId,
    },
    /// An agent joined a board.
    MemberJoined {
        /// Board id.
        board_id: BoardId,
        /// Agent who joined.
        agent: AgentRef,
        /// True when ownership or subscriber assignment triggered the join.
        #[serde(default)]
        auto: bool,
        /// True when an administrator added the agent.
        #[serde(default, skip_serializing_if = "is_false")]
        admin: bool,
        /// The role an administrator added the agent with; absent for
        /// self-joins and automatic joins, which are always members.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<crate::BoardRole>,
    },
    /// An agent left a board.
    MemberLeft {
        /// Board id.
        board_id: BoardId,
        /// Agent who left.
        agent: AgentRef,
        /// Whether this change was automatic (false for explicit leaves).
        #[serde(default)]
        auto: bool,
        /// True when an administrator removed the agent.
        #[serde(default, skip_serializing_if = "is_false")]
        admin: bool,
        /// True when the removal also released the agent's claims on the
        /// board (`remove_member` with `release`).
        #[serde(default, skip_serializing_if = "is_false")]
        released: bool,
    },
    /// A member's board role changed.
    MemberRoleChanged {
        /// Board id.
        board_id: BoardId,
        /// Member whose role changed.
        agent: AgentRef,
        /// New authority.
        role: BoardRole,
        /// Previous authority.
        previous_role: BoardRole,
        /// Whether the change was an automatic transfer during disable/expiry.
        #[serde(default)]
        auto: bool,
    },
    /// An agent started, changed or ended a board watch.
    BoardWatchChanged {
        /// Board watched.
        board_id: BoardId,
        /// Agent whose watch changed.
        agent: AgentRef,
        /// New level, or `None` when the watch was removed.
        level: Option<crate::BoardWatchLevel>,
    },
    /// A status was created.
    StatusCreated {
        /// Status row.
        status: Status,
    },
    /// A status was updated.
    StatusUpdated {
        /// Current status row.
        status: Status,
    },
    /// One kind's status set was reordered.
    StatusesReordered {
        /// The item kind whose statuses changed.
        kind: ItemKind,
        /// Every status in the new order.
        statuses: Vec<Status>,
    },
    /// A status was deleted after any contained items were moved.
    StatusDeleted {
        /// Deleted status id.
        status_id: StatusId,
        /// Kind whose status set changed.
        kind: ItemKind,
        /// Destination status for moved items.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        moved_to: Option<StatusId>,
        /// Number of items moved.
        moved: u64,
    },
    /// An item's task relations changed.
    RelationsChanged {
        /// Item whose visible relations changed.
        item_id: ItemId,
        /// Current card when this event changed card-visible state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<ItemCard>,
        /// Relations added as seen from the event's item.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        added: Vec<Relation>,
        /// Relations removed as seen from the event's item.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        removed: Vec<Relation>,
        /// Why the relation view changed.
        reason: RelationChangeReason,
        /// Whether this was derived bookkeeping on the other endpoint.
        #[serde(default)]
        derived: bool,
    },
    /// Ranks in a status column changed and clients should re-pull it.
    ColumnReranked {
        /// Status id.
        status_id: StatusId,
    },
    /// An item was created.
    ItemCreated {
        /// Item card.
        item: ItemCard,
        /// Fields initialized at creation, when a creation has structured changes.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<String>,
        /// Initial structured values, such as dependency snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Vec<ItemChange>>,
    },
    /// Editable item fields changed.
    ItemUpdated {
        /// Current item card.
        item: ItemCard,
        /// Names of fields changed.
        fields: Vec<String>,
        /// Structured before and after values; absent on events written before
        /// activity details were introduced.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Vec<ItemChange>>,
        /// Boards involved in the dependency change that caused this recount.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dependency_recount_boards: Vec<BoardId>,
    },
    /// An item changed status or position.
    ItemMoved {
        /// Current item card.
        item: ItemCard,
        /// Status it occupied before the move.
        from_status: StatusId,
        /// Why it moved.
        #[serde(default)]
        reason: MoveReason,
        /// Optional status-change explanation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<StatusMessage>,
        /// Structured status values when the move changed status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Vec<ItemChange>>,
        /// Duplicate relation removed when this move reopened the task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cleared_relation: Option<crate::ClearedRelation>,
    },
    /// A task moved to another board; the source and target each receive one row.
    ItemBoardChanged {
        /// Current item card, using its target-board identity.
        item: ItemCard,
        /// Whether this row records the departure from the source board.
        departure: bool,
        /// Board-local identity before the move.
        from: ItemBoardPosition,
        /// Board-local identity after the move.
        to: ItemBoardPosition,
        /// Optional explanation for the move.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<StatusMessage>,
        /// Structured values changed by the move.
        changes: Vec<ItemChange>,
    },
    /// An item was claimed.
    ItemClaimed {
        /// Current item card.
        item: ItemCard,
        /// Status it occupied before the claim.
        from_status: StatusId,
        /// Structured status values when the claim changed status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Vec<ItemChange>>,
        /// Owner before the claim, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_owner: Option<AgentRef>,
        /// Optional status-change explanation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<StatusMessage>,
        /// Why ownership changed hands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<HandOffReason>,
        /// Duplicate relation removed when this claim reopened the task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cleared_relation: Option<crate::ClearedRelation>,
    },
    /// An item was released.
    ItemReleased {
        /// Current item card.
        item: ItemCard,
        /// Status it occupied before the release.
        from_status: StatusId,
        /// Structured status values when the release changed status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Vec<ItemChange>>,
        /// Previous owner.
        previous_owner: AgentRef,
        /// Optional status-change explanation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<StatusMessage>,
        /// Why ownership changed hands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<HandOffReason>,
        /// Additional release context, such as expiry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ReleaseDetail>,
        /// Duplicate relation removed when this release reopened the task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cleared_relation: Option<crate::ClearedRelation>,
    },
    /// An item's owner changed outside a claim or release.
    OwnerChanged {
        /// Current item card.
        item: ItemCard,
        /// Previous owner, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_owner: Option<AgentRef>,
        /// Why ownership changed hands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<HandOffReason>,
        /// Optional explanation for the ownership change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<StatusMessage>,
    },
    /// The current owner acted without changing the item version.
    OwnerActivity {
        /// Item whose owner activity advanced.
        item_id: ItemId,
        /// Current owner.
        owner: AgentRef,
        /// Latest owner activity time.
        at: Timestamp,
    },
    /// An item's subscriber set changed.
    SubscribersChanged {
        /// Current item card.
        item: ItemCard,
        /// Newly added subscribers.
        added: Vec<AgentRef>,
        /// Removed subscribers.
        removed: Vec<AgentRef>,
    },
    /// Description revisions were purged, keeping only the current text.
    DescriptionRevisionsPurged {
        /// Current item card.
        item: ItemCard,
    },
    /// An item was deleted.
    ItemDeleted {
        /// Deleted item id.
        item_id: ItemId,
        /// Kind of the deleted item.
        kind: ItemKind,
        /// Status it occupied.
        status_id: StatusId,
        /// Last item version.
        version: u64,
        /// Parent task, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<TaskId>,
        /// Associated project, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<ProjectId>,
    },
    /// Item counters changed independently of the item row.
    ItemCounters {
        /// Item id whose counters changed.
        item_id: ItemId,
        /// Current comment count.
        comment_count: u64,
        /// Current child count, for tasks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_count: Option<u64>,
        /// Current number of non-done child tasks, for tasks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open_child_count: Option<u64>,
        /// Current task count, for projects.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_count: Option<u64>,
        /// Current open task count, for projects.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open_task_count: Option<u64>,
    },
    /// A comment or progress note was added.
    CommentAdded {
        /// Added comment.
        comment: Comment,
        /// New comment count for its item.
        comment_count: u64,
        /// Root comment id for a reply, absent for a root comment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<CommentId>,
        /// Structured mention changes, absent when the comment has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Vec<ItemChange>>,
    },
    /// The author edited a comment. The payload holds the new
    /// text only; the replaced text is a revision (`list_comment_revisions`).
    CommentEdited {
        /// The comment after the edit.
        comment: Comment,
        /// The comment's revision after the edit (the number of edits).
        revision: u64,
        /// Structured mention changes, absent when the edit changed none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Vec<ItemChange>>,
    },
    /// A comment was deleted. An audit record: it never holds text.
    CommentDeleted {
        /// Deleted comment id.
        comment_id: CommentId,
        /// Item the comment was on.
        item_id: ItemId,
        /// Root comment id when the deleted comment was a reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<CommentId>,
        /// Agent who deleted it; absent for the local administrator.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deleted_by: Option<AgentRef>,
        /// Time of the delete.
        at: Timestamp,
    },
    /// The saved earlier texts of a comment were purged. An audit
    /// record: it never holds text.
    CommentRevisionsPurged {
        /// Comment id.
        comment_id: CommentId,
        /// Item the comment is on.
        item_id: ItemId,
        /// Number of revisions removed.
        purged: u64,
        /// Agent who purged them; absent for the local administrator.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        purged_by: Option<AgentRef>,
        /// Time of the purge.
        at: Timestamp,
    },
    /// An agent reacted to a comment or to an item's description.
    ReactionAdded {
        /// Item of the target.
        item_id: ItemId,
        /// Target comment; absent for the item's description.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        comment_id: Option<CommentId>,
        /// Reaction name.
        name: ReactionName,
        /// Agent who reacted.
        agent: AgentRef,
    },
    /// An agent removed its reaction.
    ReactionRemoved {
        /// Item of the target.
        item_id: ItemId,
        /// Target comment; absent for the item's description.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        comment_id: Option<CommentId>,
        /// Reaction name.
        name: ReactionName,
        /// Agent whose reaction was removed.
        agent: AgentRef,
    },
    /// A comment thread was resolved.
    ThreadResolved {
        /// Root comment after resolution.
        root: Comment,
    },
    /// A comment thread was reopened.
    ThreadReopened {
        /// Root comment after reopening.
        root: Comment,
    },
    /// A file was attached to an item or one of its comments.
    AttachmentAdded {
        /// Item card after the attachment counter changed.
        item: ItemCard,
        /// Public attachment metadata.
        attachment: Attachment,
    },
    /// A file was detached from an item or one of its comments.
    AttachmentRemoved {
        /// Item card after the attachment counter changed.
        item: ItemCard,
        /// Public attachment metadata.
        attachment: Attachment,
    },
    /// A board label was created.
    LabelCreated {
        /// New label.
        label: Label,
    },
    /// A board label was updated.
    LabelUpdated {
        /// Current label.
        label: Label,
    },
    /// A board label was deleted after its item references were removed.
    LabelDeleted {
        /// Deleted label id.
        label_id: LabelId,
    },
    /// A project milestone was created.
    ProjectMilestoneCreated {
        project_id: ProjectId,
        milestone: crate::milestone::ProjectMilestone,
    },
    /// A project milestone was renamed.
    ProjectMilestoneRenamed {
        project_id: ProjectId,
        milestone: crate::milestone::ProjectMilestone,
    },
    /// A project's milestones were reordered.
    ProjectMilestonesReordered {
        project_id: ProjectId,
        order: Vec<crate::id::MilestoneId>,
    },
    /// A project milestone was deleted.
    ProjectMilestoneDeleted {
        project_id: ProjectId,
        milestone_id: crate::id::MilestoneId,
    },
    /// A daemon setting changed.
    SettingsChanged {
        /// Setting name.
        key: String,
        /// Current public setting value.
        value: serde_json::Value,
    },
    /// An agent was registered.
    AgentRegistered {
        /// Registered agent.
        agent: Agent,
    },
    /// An agent profile was updated.
    AgentUpdated {
        /// Current agent profile.
        agent: Agent,
    },
}

/// Event names supported by this build and advertised by the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A wiki page was created.
    WikiPageCreated,
    /// A wiki page's content changed.
    WikiPageUpdated,
    /// `board_created`
    BoardCreated,
    /// `board_updated`
    BoardUpdated,
    /// `board_deleted`
    BoardDeleted,
    /// `member_joined`
    MemberJoined,
    /// `member_left`
    MemberLeft,
    /// `member_role_changed`
    MemberRoleChanged,
    /// `board_watch_changed`
    BoardWatchChanged,
    /// `status_created`
    StatusCreated,
    /// `status_updated`
    StatusUpdated,
    /// `statuses_reordered`
    StatusesReordered,
    /// `status_deleted`
    StatusDeleted,
    /// `relations_changed`
    RelationsChanged,
    /// `column_reranked`
    ColumnReranked,
    /// `item_created`
    ItemCreated,
    /// `item_updated`
    ItemUpdated,
    /// `item_moved`
    ItemMoved,
    /// `item_board_changed`
    ItemBoardChanged,
    /// `item_claimed`
    ItemClaimed,
    /// `item_released`
    ItemReleased,
    /// `owner_changed`
    OwnerChanged,
    /// `owner_activity`
    OwnerActivity,
    /// `subscribers_changed`
    SubscribersChanged,
    /// `description_revisions_purged`
    DescriptionRevisionsPurged,
    /// `item_deleted`
    ItemDeleted,
    /// `item_counters`
    ItemCounters,
    /// `comment_added`
    CommentAdded,
    /// `thread_resolved`
    ThreadResolved,
    /// `thread_reopened`
    ThreadReopened,
    /// `comment_edited`
    CommentEdited,
    /// `comment_deleted`
    CommentDeleted,
    /// `comment_revisions_purged`
    CommentRevisionsPurged,
    /// `reaction_added`
    ReactionAdded,
    /// `reaction_removed`
    ReactionRemoved,
    /// `attachment_added`
    AttachmentAdded,
    /// `attachment_removed`
    AttachmentRemoved,
    /// `label_created`
    LabelCreated,
    /// `label_updated`
    LabelUpdated,
    /// `label_deleted`
    LabelDeleted,
    /// `project_milestone_created`
    ProjectMilestoneCreated,
    /// `project_milestone_renamed`
    ProjectMilestoneRenamed,
    /// `project_milestones_reordered`
    ProjectMilestonesReordered,
    /// `project_milestone_deleted`
    ProjectMilestoneDeleted,
    /// `settings_changed`
    SettingsChanged,
    /// `agent_registered`
    AgentRegistered,
    /// `agent_updated`
    AgentUpdated,
    /// A kind this build does not know.
    #[serde(other)]
    Unknown,
}

impl EventKind {
    /// Every event kind understood by this build.
    pub const ALL: [Self; 43] = [
        Self::BoardCreated,
        Self::BoardUpdated,
        Self::BoardDeleted,
        Self::MemberJoined,
        Self::MemberLeft,
        Self::MemberRoleChanged,
        Self::BoardWatchChanged,
        Self::StatusCreated,
        Self::StatusUpdated,
        Self::StatusesReordered,
        Self::StatusDeleted,
        Self::RelationsChanged,
        Self::ColumnReranked,
        Self::ItemCreated,
        Self::ItemUpdated,
        Self::ItemMoved,
        Self::ItemBoardChanged,
        Self::ItemClaimed,
        Self::ItemReleased,
        Self::OwnerChanged,
        Self::OwnerActivity,
        Self::SubscribersChanged,
        Self::DescriptionRevisionsPurged,
        Self::ItemDeleted,
        Self::ItemCounters,
        Self::CommentAdded,
        Self::AttachmentAdded,
        Self::AttachmentRemoved,
        Self::LabelCreated,
        Self::LabelUpdated,
        Self::LabelDeleted,
        Self::SettingsChanged,
        Self::AgentRegistered,
        Self::AgentUpdated,
        Self::ThreadResolved,
        Self::ThreadReopened,
        Self::CommentEdited,
        Self::CommentDeleted,
        Self::CommentRevisionsPurged,
        Self::ReactionAdded,
        Self::ReactionRemoved,
        Self::WikiPageCreated,
        Self::WikiPageUpdated,
    ];

    /// Wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BoardCreated => "board_created",
            Self::BoardUpdated => "board_updated",
            Self::BoardDeleted => "board_deleted",
            Self::MemberJoined => "member_joined",
            Self::MemberLeft => "member_left",
            Self::MemberRoleChanged => "member_role_changed",
            Self::BoardWatchChanged => "board_watch_changed",
            Self::StatusCreated => "status_created",
            Self::StatusUpdated => "status_updated",
            Self::StatusesReordered => "statuses_reordered",
            Self::StatusDeleted => "status_deleted",
            Self::RelationsChanged => "relations_changed",
            Self::ColumnReranked => "column_reranked",
            Self::ItemCreated => "item_created",
            Self::ItemUpdated => "item_updated",
            Self::ItemMoved => "item_moved",
            Self::ItemBoardChanged => "item_board_changed",
            Self::ItemClaimed => "item_claimed",
            Self::ItemReleased => "item_released",
            Self::OwnerChanged => "owner_changed",
            Self::OwnerActivity => "owner_activity",
            Self::SubscribersChanged => "subscribers_changed",
            Self::DescriptionRevisionsPurged => "description_revisions_purged",
            Self::ItemDeleted => "item_deleted",
            Self::ItemCounters => "item_counters",
            Self::CommentAdded => "comment_added",
            Self::ThreadResolved => "thread_resolved",
            Self::ThreadReopened => "thread_reopened",
            Self::CommentEdited => "comment_edited",
            Self::CommentDeleted => "comment_deleted",
            Self::CommentRevisionsPurged => "comment_revisions_purged",
            Self::ReactionAdded => "reaction_added",
            Self::ReactionRemoved => "reaction_removed",
            Self::AttachmentAdded => "attachment_added",
            Self::WikiPageCreated => "wiki_page_created",
            Self::WikiPageUpdated => "wiki_page_updated",
            Self::AttachmentRemoved => "attachment_removed",
            Self::LabelCreated => "label_created",
            Self::LabelUpdated => "label_updated",
            Self::LabelDeleted => "label_deleted",
            Self::ProjectMilestoneCreated => "project_milestone_created",
            Self::ProjectMilestoneRenamed => "project_milestone_renamed",
            Self::ProjectMilestonesReordered => "project_milestones_reordered",
            Self::ProjectMilestoneDeleted => "project_milestone_deleted",
            Self::SettingsChanged => "settings_changed",
            Self::AgentRegistered => "agent_registered",
            Self::AgentUpdated => "agent_updated",
            Self::Unknown => "unknown",
        }
    }

    /// Looks up a known kind, returning Unknown for future values.
    pub fn from_name(name: &str) -> Self {
        match name {
            "project_milestone_created" => Self::ProjectMilestoneCreated,
            "project_milestone_renamed" => Self::ProjectMilestoneRenamed,
            "project_milestones_reordered" => Self::ProjectMilestonesReordered,
            "project_milestone_deleted" => Self::ProjectMilestoneDeleted,
            _ => Self::ALL
                .into_iter()
                .find(|kind| kind.as_str() == name)
                .unwrap_or(Self::Unknown),
        }
    }
}

impl EventBody {
    /// The wire kind for this payload.
    pub const fn kind(&self) -> EventKind {
        match self {
            Self::BoardCreated { .. } => EventKind::BoardCreated,
            Self::BoardUpdated { .. } => EventKind::BoardUpdated,
            Self::BoardDeleted { .. } => EventKind::BoardDeleted,
            Self::MemberJoined { .. } => EventKind::MemberJoined,
            Self::MemberLeft { .. } => EventKind::MemberLeft,
            Self::MemberRoleChanged { .. } => EventKind::MemberRoleChanged,
            Self::BoardWatchChanged { .. } => EventKind::BoardWatchChanged,
            Self::StatusCreated { .. } => EventKind::StatusCreated,
            Self::StatusUpdated { .. } => EventKind::StatusUpdated,
            Self::StatusesReordered { .. } => EventKind::StatusesReordered,
            Self::StatusDeleted { .. } => EventKind::StatusDeleted,
            Self::RelationsChanged { .. } => EventKind::RelationsChanged,
            Self::ColumnReranked { .. } => EventKind::ColumnReranked,
            Self::ItemCreated { .. } => EventKind::ItemCreated,
            Self::ItemUpdated { .. } => EventKind::ItemUpdated,
            Self::ItemMoved { .. } => EventKind::ItemMoved,
            Self::ItemBoardChanged { .. } => EventKind::ItemBoardChanged,
            Self::ItemClaimed { .. } => EventKind::ItemClaimed,
            Self::ItemReleased { .. } => EventKind::ItemReleased,
            Self::OwnerChanged { .. } => EventKind::OwnerChanged,
            Self::OwnerActivity { .. } => EventKind::OwnerActivity,
            Self::SubscribersChanged { .. } => EventKind::SubscribersChanged,
            Self::DescriptionRevisionsPurged { .. } => EventKind::DescriptionRevisionsPurged,
            Self::ItemDeleted { .. } => EventKind::ItemDeleted,
            Self::ItemCounters { .. } => EventKind::ItemCounters,
            Self::CommentAdded { .. } => EventKind::CommentAdded,
            Self::ThreadResolved { .. } => EventKind::ThreadResolved,
            Self::ThreadReopened { .. } => EventKind::ThreadReopened,
            Self::CommentEdited { .. } => EventKind::CommentEdited,
            Self::CommentDeleted { .. } => EventKind::CommentDeleted,
            Self::CommentRevisionsPurged { .. } => EventKind::CommentRevisionsPurged,
            Self::ReactionAdded { .. } => EventKind::ReactionAdded,
            Self::ReactionRemoved { .. } => EventKind::ReactionRemoved,
            Self::AttachmentAdded { .. } => EventKind::AttachmentAdded,
            Self::WikiPageCreated { .. } => EventKind::WikiPageCreated,
            Self::WikiPageUpdated { .. } => EventKind::WikiPageUpdated,
            Self::AttachmentRemoved { .. } => EventKind::AttachmentRemoved,
            Self::LabelCreated { .. } => EventKind::LabelCreated,
            Self::LabelUpdated { .. } => EventKind::LabelUpdated,
            Self::LabelDeleted { .. } => EventKind::LabelDeleted,
            Self::ProjectMilestoneCreated { .. } => EventKind::ProjectMilestoneCreated,
            Self::ProjectMilestoneRenamed { .. } => EventKind::ProjectMilestoneRenamed,
            Self::ProjectMilestonesReordered { .. } => EventKind::ProjectMilestonesReordered,
            Self::ProjectMilestoneDeleted { .. } => EventKind::ProjectMilestoneDeleted,
            Self::SettingsChanged { .. } => EventKind::SettingsChanged,
            Self::AgentRegistered { .. } => EventKind::AgentRegistered,
            Self::AgentUpdated { .. } => EventKind::AgentUpdated,
        }
    }

    /// Decodes the data of a known event, returning None for unknown kinds.
    pub fn decode(kind: &str, data: serde_json::Value) -> Result<Option<Self>, serde_json::Error> {
        if EventKind::from_name(kind) == EventKind::Unknown {
            return Ok(None);
        }
        let mut map = serde_json::Map::with_capacity(2);
        map.insert(
            "kind".to_owned(),
            serde_json::Value::String(kind.to_owned()),
        );
        map.insert("data".to_owned(), data);
        serde_json::from_value(serde_json::Value::Object(map)).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentName;
    use crate::item::ItemKey;
    use crate::rank::Rank;

    fn item_card() -> ItemCard {
        let creator = AgentRef {
            id: AgentId::new(),
            name: AgentName::parse("worker").unwrap(),
            presence: None,
        };
        ItemCard {
            appearance: crate::appearance::ProjectAppearance::default(),
            estimate: None,
            due: None,
            id: TaskId::new().into(),
            board_id: BoardId::new(),
            kind: ItemKind::Task,
            duplicate_of: None,
            number: 1,
            key: Some(ItemKey::parse("history/1").unwrap()),
            title: ItemTitle::parse("History item").unwrap(),
            status_id: StatusId::new(),
            waiting_on: None,
            waiting_by: None,
            waiting_question: None,
            waiting_questions: None,
            wait_id: None,
            waiting_since: None,
            waits: Vec::new(),
            status_category: None,
            rank: Rank::first(),
            owner: None,
            subscriber_ids: Vec::new(),
            subscriber_count: 0,
            attachment_count: 0,
            priority: Priority::None,
            labels: Vec::new(),
            pull_requests: Vec::new(),
            fields: crate::field::ItemFields::new(),
            project_id: None,
            milestone: None,
            parent_id: None,
            version: 1,
            comment_count: 0,
            child_count: Some(0),
            open_child_count: Some(0),
            open_deps: None,
            dep_count: None,
            task_count: None,
            open_task_count: None,
            created_by: creator,
            created_at: Timestamp(1),
            updated_at: Timestamp(1),
            status_changed_at: Timestamp(1),
            claimed_at: None,
            owner_active_at: None,
            completed_at: None,
            deleted: false,
        }
    }

    #[test]
    fn event_envelope_has_board_and_item_and_round_trips() {
        let item_id = TaskId::new();
        let event = Event {
            seq: Seq(7),
            tag: EventTag(9),
            at: Timestamp(1),
            actor: Some(AgentId::new()),
            actor_name: "worker".to_owned(),
            actor_parent: None,
            via: None,
            board: Some(BoardId::new()),
            item: Some(item_id.into()),
            body: EventBody::ItemCounters {
                item_id: item_id.into(),
                comment_count: 2,
                child_count: Some(3),
                open_child_count: Some(3),
                task_count: None,
                open_task_count: None,
            },
            surface: None,
            client_session: None,
            redacted: false,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["kind"], "item_counters");
        assert_eq!(json["board"], event.board.unwrap().to_string());
        assert_eq!(json["item"], item_id.to_string());
        assert_eq!(json["data"]["child_count"], 3);
        assert_eq!(serde_json::from_value::<Event>(json).unwrap(), event);
    }

    #[test]
    fn item_change_families_round_trip_with_field_tags() {
        let item = ItemSnapshot {
            id: TaskId::new().into(),
            number: 7,
            title: ItemTitle::parse("Parent item").unwrap(),
            board: None,
        };
        let status_from = StatusSnapshot {
            id: StatusId::new(),
            name: StatusName::parse("Backlog").unwrap(),
            category: StatusCategory::Backlog,
        };
        let status_to = StatusSnapshot {
            id: StatusId::new(),
            name: StatusName::parse("Active").unwrap(),
            category: StatusCategory::Active,
        };
        let label = LabelSnapshot {
            id: LabelId::new(),
            name: LabelName::parse("Bug").unwrap(),
            color: Some(Color::parse("#abc").unwrap()),
        };
        let subscriber = AgentRef {
            id: AgentId::new(),
            name: AgentName::parse("subscriber").unwrap(),
            presence: None,
        };
        let waiting_agent = AgentRef {
            id: AgentId::new(),
            name: AgentName::parse("waiting-agent").unwrap(),
            presence: None,
        };
        let changes = [
            ItemChange::Priority {
                from: Priority::Low,
                to: Priority::High,
            },
            ItemChange::Status {
                from: status_from,
                to: status_to,
            },
            ItemChange::ProjectId {
                from: Some(item.clone()),
                to: None,
            },
            ItemChange::ParentId {
                from: None,
                to: Some(item.clone()),
            },
            ItemChange::Title {
                from: "Old title".to_owned(),
                to: "New title".to_owned(),
            },
            ItemChange::Description { revision: 3 },
            ItemChange::Labels {
                added: vec![label.clone()],
                removed: vec![label],
            },
            ItemChange::PullRequests {
                added: vec!["owner/repo#12".to_owned()],
                removed: vec!["owner/repo#11".to_owned()],
            },
            ItemChange::Links {
                added: vec!["blocks=tsk_00000000000000000000000000".to_owned()],
                removed: vec!["relates=prj_00000000000000000000000000".to_owned()],
            },
            ItemChange::Subscribers {
                added: vec![subscriber.clone()],
                removed: vec![subscriber],
            },
            ItemChange::Dependencies {
                added: vec![item],
                removed: Vec::new(),
            },
            ItemChange::WaitingOn {
                from: None,
                to: Some(WaitingSnapshot {
                    agent: waiting_agent,
                    question: "Which API shape should I use?".to_owned(),
                    wait_id: None,
                    questions: None,
                    asker: None,
                }),
                comment: None,
                answers: None,
                reactivated: false,
                target_expired: false,
                clear_kind: None,
                forced: false,
                reason: None,
            },
        ];

        for change in changes {
            let encoded = serde_json::to_value(&change).unwrap();
            assert!(encoded.get("field").is_some());
            assert!(encoded.get("data").is_none());
            assert_eq!(
                serde_json::from_value::<ItemChange>(encoded).unwrap(),
                change
            );
        }

        // A change field from a newer daemon decodes as Unknown, values and all.
        let newer = serde_json::json!({"field": "future_change", "value": "ignored"});
        assert_eq!(
            serde_json::from_value::<ItemChange>(newer).unwrap(),
            ItemChange::Unknown
        );
    }

    #[test]
    fn old_item_events_decode_without_new_optional_fields() {
        let item = item_card();
        let previous_owner = AgentRef {
            id: AgentId::new(),
            name: AgentName::parse("previous").unwrap(),
            presence: None,
        };
        let old_events = [
            EventBody::ItemUpdated {
                item: item.clone(),
                fields: vec!["title".to_owned()],
                changes: None,
                dependency_recount_boards: Vec::new(),
            },
            EventBody::ItemClaimed {
                item: item.clone(),
                from_status: item.status_id,
                changes: None,
                previous_owner: None,
                message: None,
                reason: None,
                cleared_relation: None,
            },
            EventBody::ItemReleased {
                item: item.clone(),
                from_status: item.status_id,
                changes: None,
                previous_owner,
                message: None,
                reason: None,
                detail: None,
                cleared_relation: None,
            },
            EventBody::ItemMoved {
                item: item.clone(),
                from_status: item.status_id,
                reason: MoveReason::Move,
                message: None,
                changes: None,
                cleared_relation: None,
            },
            EventBody::OwnerChanged {
                item,
                previous_owner: None,
                reason: None,
                message: None,
            },
        ];

        for event in old_events {
            let mut encoded = serde_json::to_value(&event).unwrap();
            let data = encoded["data"].as_object_mut().unwrap();
            data.remove("changes");
            data.remove("reason");
            let decoded: EventBody = serde_json::from_value(encoded).unwrap();
            match decoded {
                EventBody::ItemUpdated { changes, .. } | EventBody::ItemMoved { changes, .. } => {
                    assert_eq!(changes, None);
                }
                EventBody::ItemClaimed {
                    changes, reason, ..
                }
                | EventBody::ItemReleased {
                    changes, reason, ..
                } => {
                    assert_eq!(changes, None);
                    assert_eq!(reason, None);
                }
                EventBody::OwnerChanged { reason, .. } => assert_eq!(reason, None),
                _ => panic!("unexpected event kind"),
            }
        }
    }

    #[test]
    fn unknown_handoff_reasons_decode_as_unknown() {
        let item = item_card();
        let old_owner = AgentRef {
            id: AgentId::new(),
            name: AgentName::parse("previous").unwrap(),
            presence: None,
        };
        let events = [
            EventBody::ItemClaimed {
                item: item.clone(),
                from_status: item.status_id,
                changes: None,
                previous_owner: None,
                message: None,
                reason: Some(HandOffReason::Claimed),
                cleared_relation: None,
            },
            EventBody::ItemReleased {
                item: item.clone(),
                from_status: item.status_id,
                changes: None,
                previous_owner: old_owner,
                message: None,
                reason: Some(HandOffReason::Released),
                detail: None,
                cleared_relation: None,
            },
            EventBody::OwnerChanged {
                item,
                previous_owner: None,
                reason: Some(HandOffReason::Assigned),
                message: None,
            },
        ];

        for event in events {
            let mut encoded = serde_json::to_value(&event).unwrap();
            encoded["data"]["reason"] = serde_json::json!("future_reason");
            let decoded = EventBody::decode(event.kind().as_str(), encoded["data"].clone())
                .unwrap()
                .unwrap();
            let (EventBody::ItemClaimed { reason, .. }
            | EventBody::ItemReleased { reason, .. }
            | EventBody::OwnerChanged { reason, .. }) = decoded
            else {
                panic!("unexpected event kind");
            };
            assert_eq!(reason, Some(HandOffReason::Unknown));
        }
    }

    #[test]
    fn waiting_on_empty_answers_round_trips_as_empty_array() {
        let raw = serde_json::json!({
            "field": "waiting_on",
            "from": null,
            "to": null,
            "answers": []
        });
        let decoded: ItemChange = serde_json::from_value(raw).unwrap();
        let ItemChange::WaitingOn { answers, .. } = &decoded else {
            panic!("expected waiting_on change");
        };
        assert_eq!(answers.as_deref(), Some(&[][..]));
        let encoded = serde_json::to_value(&decoded).unwrap();
        assert_eq!(encoded.get("answers"), Some(&serde_json::json!([])));
    }

    #[test]
    fn waiting_on_target_expired_round_trips_and_skips_false() {
        let snapshot = WaitingSnapshot {
            agent: AgentRef {
                id: AgentId::new(),
                name: AgentName::parse("expiring").unwrap(),
                presence: None,
            },
            question: "Ready to ship?".to_owned(),
            wait_id: None,
            questions: None,
            asker: None,
        };
        let expired = ItemChange::WaitingOn {
            from: Some(snapshot.clone()),
            to: Some(snapshot.clone()),
            comment: None,
            answers: None,
            reactivated: false,
            target_expired: true,
            clear_kind: None,
            forced: false,
            reason: None,
        };
        let encoded = serde_json::to_value(&expired).unwrap();
        assert_eq!(
            encoded.get("target_expired"),
            Some(&serde_json::json!(true))
        );
        assert!(encoded.get("reactivated").is_none());
        assert_eq!(
            serde_json::from_value::<ItemChange>(encoded).unwrap(),
            expired
        );

        let active = ItemChange::WaitingOn {
            from: None,
            to: Some(snapshot),
            comment: None,
            answers: None,
            reactivated: false,
            target_expired: false,
            clear_kind: None,
            forced: false,
            reason: None,
        };
        let encoded_active = serde_json::to_value(&active).unwrap();
        assert!(encoded_active.get("target_expired").is_none());
        assert_eq!(
            serde_json::from_value::<ItemChange>(encoded_active).unwrap(),
            active
        );
    }
}
