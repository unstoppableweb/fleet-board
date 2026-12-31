//! The backend-neutral storage contract for fleet-board (ARCHITECTURE §§5–6).
//!
//! The store owns atomic domain operations, the durable event log, and a
//! bounded live feed. Its API uses validated domain inputs and values from
//! [`board_core`]; concrete storage backends stay behind [`Store`].

use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
    sync::Arc,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use board_core::{
    ActivityQuery, ActivitySince, ActorRef, Agent, AgentId, AgentLookup, AgentPatch, AgentRef,
    AgentState, AnswerWait, Attachment, AttachmentId, AttachmentName, BlobDigest, Board, BoardId,
    BoardRef, BoardRole, BoardSlug, ClearedRelation, Comment, CommentBody, CommentId, CommentKind,
    CommentRevision, ConflictReason, ContentType, CoreError, Cursor, DescriptionRevision, Event,
    Fingerprint, IdempotencyKey, ItemBoardMoved, ItemCard, ItemDetail, ItemId, ItemKind, ItemRef,
    ItemSort, Label, LabelId, LabelRef, MentionListItem, MentionOutcome, MilestoneCatalog,
    MilestoneId, MilestoneName, NewAgent, NotRepointed, NotSubscribedRelation, Page, PageRequest,
    PageToken, PresenceState, ProjectId, ProjectMilestone, PullRequestRef, ReactionName,
    ReactionSummary, RelatedItem, RelationRecord, RepoRef, ResolvedRef, Sha256Hex, Status,
    StatusId, StatusMessage, StatusRef, TaskId, Timestamp, TokenDigest, WikiLimits, WikiPath,
    filter::{QueryOrder, ResolvedFilter},
    id::WikiPageId,
    input::{
        BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, LabelPatch, MarkDuplicate, MoveTo,
        NewBoard, NewItem, NewLabel, NewStatus, Precondition, ReleaseItem, SetOwner, StatusPatch,
    },
};

mod inbox;
pub use inbox::*;
mod wiki;
pub use board_core::wiki::{WikiPage, WikiPageHead};
pub use wiki::WikiRevision;

pub mod commit_note;
mod read_watch;
pub use read_watch::{ReadWatch, WriteDependency};
#[cfg(feature = "conformance")]
pub mod conformance;
pub mod write_scope;

/// Capacity of the bounded store event feed.
pub const EVENT_FEED_CAPACITY: usize = 4_096;

/// The caller-supplied identity and time for one mutation.
#[derive(Debug, Clone)]
pub struct WriteCtx {
    /// Who initiated the operation, with the credential to revalidate atomically.
    /// Agent writes must fail `Unauthorized` if the credential or active state
    /// changed before the transaction executes, even for an idempotent replay.
    pub actor: ActorRef,
    /// The operation's deterministic timestamp.
    pub now: Timestamp,
    /// Optional retry key and canonical request fingerprint.
    pub idempotency: Option<Idempotency>,
    /// The client surface the request came through, stamped on the
    /// events and comments it writes; `None` for internal writes.
    pub surface: Option<board_core::Surface>,
    /// Optional client-reported claim (`Board-Session`): 1 to 256 ASCII bytes
    /// from `[A-Za-z0-9_.-]`. Not an access boundary; the daemon checks it for session writes.
    pub client_session: Option<String>,
}

impl WriteCtx {
    /// The surface its writes record: `Surface::stored` (never `Unknown`).
    #[must_use]
    pub fn stored_surface(&self) -> Option<board_core::Surface> {
        self.surface.map(board_core::Surface::stored)
    }

    /// Validated caller session recorded on writes, or `None` when absent or
    /// rejected by [`board_core::is_valid_client_session`].
    #[must_use]
    pub fn stored_client_session(&self) -> Option<&str> {
        self.client_session
            .as_deref()
            .filter(|value| board_core::is_valid_client_session(value))
    }
}

/// The identity used to make a mutation safe to retry.
#[derive(Debug, Clone)]
pub struct Idempotency {
    /// The client-chosen retry key.
    pub key: IdempotencyKey,
    /// The command name, such as `item.create`.
    pub method: String,
    /// The fingerprint of the command and its canonical parameters.
    pub fingerprint: Fingerprint,
}

/// Input to an atomic attachment insertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    /// Item to attach the blob to.
    pub item: ItemId,
    /// Comment to attach the blob to, when present.
    pub comment: Option<CommentId>,
    /// Blob reference with a `sha256/<digest>` key for a new write.
    pub blob: BlobDigest,
    /// Sanitised display name.
    pub name: AttachmentName,
    /// Sniffed content type stored with the attachment.
    pub content_type: ContentType,
    /// Current per-board quota advertised to callers.
    pub quota_bytes: u64,
    /// Current daemon-wide quota advertised to callers.
    pub total_quota_bytes: u64,
    /// Expected item owner, when the request carries an owner guard.
    pub if_owner: Option<Option<AgentId>>,
    /// Expected board id, when the request carries a board guard.
    pub if_board: Option<BoardId>,
}

/// What upload admission needs to know before reading an upload's body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentAdmission {
    /// The item's current card (its board, owner and counters).
    pub card: ItemCard,
    /// Whether the uploading agent is a member of the item's board.
    pub member: bool,
    /// Whether the requested comment is on this item; true without one.
    pub comment_on_item: bool,
    /// Whether the requested comment is a tombstone: an upload to
    /// it is refused with `comment_deleted`; false without one.
    pub comment_deleted: bool,
    /// Attachment bytes already counted against the board's quota.
    pub used_bytes: u64,
    /// Attachment bytes already counted across every board.
    pub total_used_bytes: u64,
    /// Current name of the item's board.
    pub board_name: String,
}

/// Builds the canonical fingerprint used for `attachment.add` idempotency.
/// The fields are length-prefixed so concatenation cannot create collisions.
pub fn attachment_add_fingerprint(
    item: ItemId,
    comment: Option<CommentId>,
    name: &AttachmentName,
    declared_type: Option<&ContentType>,
    sha256: &Sha256Hex,
    size: u64,
) -> Fingerprint {
    attachment_fingerprint(
        b"board.attachment.add.v3\0",
        item,
        comment,
        name,
        declared_type,
        sha256,
        size,
    )
}

pub fn attachment_add_v2_fingerprint(
    item: ItemId,
    comment: Option<CommentId>,
    name: &AttachmentName,
    declared_type: Option<&ContentType>,
    sha256: &Sha256Hex,
    size: u64,
) -> Fingerprint {
    attachment_fingerprint(
        b"board.attachment.add.v2\0",
        item,
        comment,
        name,
        declared_type,
        sha256,
        size,
    )
}

pub fn legacy_attachment_add_fingerprint(
    item: ItemId,
    comment: Option<CommentId>,
    raw_name: &str,
    declared_type: Option<&ContentType>,
    sha256: &Sha256Hex,
    size: u64,
) -> Fingerprint {
    attachment_fingerprint(
        b"board.attachment.add.v1\0",
        item,
        comment,
        &AttachmentName::legacy_upload_name(raw_name),
        declared_type,
        sha256,
        size,
    )
}

fn attachment_fingerprint(
    domain: &[u8],
    item: ItemId,
    comment: Option<CommentId>,
    name: &AttachmentName,
    declared_type: Option<&ContentType>,
    sha256: &Sha256Hex,
    size: u64,
) -> Fingerprint {
    let fields = [
        item.to_string(),
        comment.map_or_else(String::new, |id| id.to_string()),
        name.as_str().to_owned(),
        sha256.as_str().to_owned(),
    ];
    let mut digest = Sha256::new();
    digest.update(domain);
    for field in fields {
        let bytes = field.as_bytes();
        digest.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
        digest.update(bytes);
    }
    match declared_type {
        Some(declared_type) => {
            digest.update([1]);
            let bytes = declared_type.as_str().as_bytes();
            digest.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
            digest.update(bytes);
        }
        None => digest.update([0]),
    }
    digest.update(size.to_be_bytes());
    Fingerprint::from_bytes(digest.finalize().into())
}

/// The identity of one ledger row: its cursor and the time the request
/// wrote it. A later row under the same key can reuse the cursor, never
/// the write time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerRow {
    /// Cursor of the mutation that wrote the row.
    pub cursor: Cursor,
    /// Time the request wrote the row.
    pub created_at: Timestamp,
}

impl StoredResult {
    /// The identity of the row that holds this result.
    #[must_use]
    pub const fn row(&self) -> LedgerRow {
        LedgerRow {
            cursor: self.cursor,
            created_at: self.created_at,
        }
    }
}

/// A persisted mutation value and the exact cursor stored with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResult {
    /// Trusted source for finishing a hosted delete's pending blob erasure.
    pub erasure: Option<ErasureSource>,
    /// Serialized store result, decoded by the caller for the original method.
    pub value: serde_json::Value,
    /// Cursor of the original mutation, never the current log head.
    pub cursor: Cursor,
    /// Caller's private cursor when this operation changed its inbox.
    pub inbox_cursor: Option<Cursor>,
    /// Time the request wrote this ledger row, also when it reused a cursor.
    pub created_at: Timestamp,
}

/// A mutation result, its committed events, and the cursor after the write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written<T> {
    /// Trusted erasure source for a hosted delete replay.
    pub erasure: Option<ErasureSource>,
    /// The command's result value.
    pub value: T,
    /// Events committed by this operation; empty for a no-op or replay.
    pub events: Vec<Arc<Event>>,
    /// Cursor at the end of the operation's committed events, or the
    /// snapshot cursor used for a no-op or replay.
    pub cursor: Cursor,
    /// Caller's private cursor when this operation changed its inbox.
    pub inbox_cursor: Option<Cursor>,
    /// Whether an idempotency key or item key returned an earlier result.
    pub replayed: bool,
}

/// A thread's root and the outcome of a resolve or reopen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadChanged {
    /// The root after the operation. Flattened to decode resolve/reopen retry rows written before schema 35.
    #[serde(flatten)]
    pub root: Comment,
    /// Whether the original call changed the root. Retry rows written before schema 35 omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
}

/// A read result and the cursor for the snapshot it observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot<T> {
    /// The value read from the snapshot.
    pub value: T,
    /// The event cursor consistent with the value.
    pub cursor: Cursor,
}

/// Returns the authenticated agent for a self-only request.
pub fn personal_owner(actor: &ActorRef) -> Result<AgentId, StoreError> {
    match actor {
        ActorRef::Agent { agent, .. } => Ok(agent.id),
        _ => Err(StoreError::Unauthorized),
    }
}

/// Bounds a whole-list write to the web tree's inventory limit.
pub fn validate_board_order(ids: &[BoardId]) -> Result<(), StoreError> {
    if ids.len() > 10_000 || ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err(StoreError::Invalid(
            "expected at most 10000 distinct board IDs".into(),
        ));
    }
    Ok(())
}

/// Checks the revision before changing the order, even for identical input.
pub fn board_order_revision(current: i64, expected: i64, same: bool) -> Result<i64, StoreError> {
    if current != expected {
        return Err(ConflictReason::BoardOrderChanged.into());
    }
    current
        .checked_add(i64::from(!same))
        .ok_or_else(|| StoreError::Internal("board order revision exhausted".into()))
}

/// The caller's visible favorites in item ID order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FavoritesPage {
    /// Stable IDs of tasks and projects.
    pub items: Vec<ItemId>,
    /// Continue after the last returned ID.
    pub next: Option<PageToken>,
    /// Private stream head in the same read snapshot.
    pub inbox_cursor: Cursor,
}

impl FavoritesPage {
    /// Validate the page before reading. An exact lookup takes no page controls.
    pub fn bounds(
        item: Option<ItemId>,
        page: Option<&PageRequest>,
    ) -> Result<(u32, Option<ItemId>), StoreError> {
        if item.is_some() && page.is_some() {
            return Err(StoreError::Invalid("exact lookup takes no page".into()));
        }
        let Some(page) = page else {
            return Ok((50, None));
        };
        if !(1..=200).contains(&page.limit) {
            return Err(StoreError::Invalid("limit must be 1 to 200".into()));
        }
        let after = page
            .after
            .as_ref()
            .map(|token| token.0.parse())
            .transpose()?;
        Ok((page.limit, after))
    }

    /// Convert a read with one lookahead row into a page.
    pub fn from_rows(mut items: Vec<ItemId>, limit: u32, inbox_cursor: Cursor) -> Self {
        let next = if items.len() > limit as usize {
            items.truncate(limit as usize);
            items.last().map(|id| PageToken(id.to_string()))
        } else {
            None
        };
        Self {
            items,
            next,
            inbox_cursor,
        }
    }
}

/// A filtered agent page. Presence predicates use the daemon's recent and
/// connected sets; the backend applies them before paging.
#[derive(Debug, Clone)]
pub struct AgentListQuery {
    /// Keyset page in name order.
    pub page: PageRequest,
    /// Optional direct-parent filter.
    pub parent: Option<AgentLookup>,
    /// Optional presence-state filter. Duplicates are ignored; an empty list
    /// matches no agents.
    pub presence: Option<Vec<PresenceState>>,
    /// Optional board membership filter.
    pub board: Option<BoardId>,
    /// Agents holding an open authenticated stream count as active.
    pub connected_agents: Vec<AgentId>,
    /// Agents seen recently in memory, including requests not yet written to SQLite.
    pub recent_agents: Vec<AgentId>,
    /// Current time used to give expiry precedence over all other states.
    pub now: Timestamp,
}

/// Who reads the `delivery` summaries of a member page.
/// The store decides per member, in the same read as the page, whether the
/// reader may see the summary. Every other member has none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeliveryReader {
    /// No summary for any member. The default, so a query that names no
    /// reader fails closed.
    #[default]
    Nobody,
    /// The local administrator: the summary of every member.
    All,
    /// An agent: the summary of the agent itself and of each member that is
    /// a member of a board of which the agent is also a member.
    SharedWith(AgentId),
}

/// A board member page ordered by daemon-derived presence and then name.
#[derive(Debug, Clone)]
pub struct MemberListQuery {
    /// Board whose membership is listed.
    pub board: BoardId,
    /// Keyset page in `(presence state, name)` order.
    pub page: PageRequest,
    /// Agents holding an open authenticated stream count as active.
    pub connected_agents: Vec<AgentId>,
    /// Agents seen recently in memory, including requests not yet written to SQLite.
    pub recent_agents: Vec<AgentId>,
    /// Current time used to give expiry precedence over all other states,
    /// and to decide whether a member's `delivery` summary is `inactive`.
    pub now: Timestamp,
    /// Who reads the page's `delivery` summaries.
    pub delivery_reader: DeliveryReader,
}

/// Named filters resolved in the same snapshot as a member-scoped list.
#[derive(Debug, Default)]
pub struct ItemListRefs {
    /// Optional status name or ID on the requested board.
    pub status: Option<StatusRef>,
    /// Optional task reference, including a board-qualified alias.
    pub parent: Option<ItemRef>,
    /// Optional project reference, including a board-qualified alias.
    pub project: Option<ItemRef>,
}

/// A board together with both ordered status sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardWithStatuses {
    /// The board.
    pub board: Board,
    /// The board's statuses, in column order.
    pub task_statuses: Vec<Status>,
    /// Project statuses in column order.
    pub project_statuses: Vec<Status>,
    /// Former slugs that still resolve to this board.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<BoardSlug>,
}

/// The result of creating a item, including whether it was newly inserted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemCreated {
    /// The current item card.
    pub item: ItemCard,
    /// Whether this call created the item rather than finding its key.
    pub created: bool,
    /// Resolved and unresolved mentions and their side-effect outcomes.
    #[serde(flatten)]
    pub mentions: MentionOutcome,
}

/// The result of updating an item, including mention side effects.
///
/// A keyed retry replays the stored result, and `update_item` stored a bare
/// [`ItemCard`] before this result type existed, so that shape still
/// decodes (with no mention outcome).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemUpdated {
    /// Current item card.
    pub item: ItemCard,
    /// Resolved and unresolved mentions and their side-effect outcomes.
    #[serde(flatten)]
    pub mentions: MentionOutcome,
}

/// An item transition and any duplicate relation it cleared by reopening.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemTransition {
    /// Current item card.
    pub item: ItemCard,
    /// Relation removed by leaving the done category, with its transfer record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_relation: Option<ClearedRelation>,
}

impl<'de> Deserialize<'de> for ItemTransition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Current {
                item: ItemCard,
                #[serde(default)]
                cleared_relation: Option<ClearedRelation>,
            },
            // Idempotency rows written before ItemTransition existed contain
            // the bare ItemCard returned by move, claim, and release.
            Legacy(ItemCard),
        }

        match Repr::deserialize(deserializer)? {
            Repr::Current {
                item,
                cleared_relation,
            } => Ok(Self {
                item,
                cleared_relation,
            }),
            Repr::Legacy(item) => Ok(Self {
                item,
                cleared_relation: None,
            }),
        }
    }
}

impl std::ops::Deref for ItemTransition {
    type Target = ItemCard;

    fn deref(&self) -> &Self::Target {
        &self.item
    }
}

impl PartialEq<ItemCard> for ItemTransition {
    fn eq(&self, other: &ItemCard) -> bool {
        self.item == *other
    }
}

/// Complete result of atomically marking one task as a duplicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkDuplicateResult {
    /// Duplicate card after its status and ownership changed.
    pub item: ItemCard,
    /// Canonical task card.
    pub canonical: ItemCard,
    /// Dependents whose dependency edges moved to the canonical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repointed: Vec<RelatedItem>,
    /// Dependents whose dependency edges remained on the duplicate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_repointed: Vec<NotRepointed>,
    /// Agents newly subscribed to the canonical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribed: Vec<AgentRef>,
    /// Candidates that could not be subscribed to the canonical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_subscribed: Vec<NotSubscribedRelation>,
}

#[derive(Deserialize)]
struct ItemUpdatedCurrent {
    item: ItemCard,
    #[serde(flatten)]
    mentions: MentionOutcome,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ItemUpdatedWire {
    Current(ItemUpdatedCurrent),
    Legacy(ItemCard),
}

impl<'de> Deserialize<'de> for ItemUpdated {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match ItemUpdatedWire::deserialize(deserializer)? {
            ItemUpdatedWire::Current(current) => Self {
                item: current.item,
                mentions: current.mentions,
            },
            ItemUpdatedWire::Legacy(item) => Self {
                item,
                mentions: MentionOutcome::default(),
            },
        })
    }
}

/// Options for one comment write.
#[derive(Debug, Clone, Copy, Default)]
pub struct CommentOptions {
    /// Comment or progress note.
    pub kind: CommentKind,
    /// Root comment for a reply.
    pub reply_to: Option<CommentId>,
    /// Checks on the target item before writing.
    pub precondition: Precondition,
    /// Allow mention notices and automatic subscriptions only for board members.
    pub mentions_members_only: bool,
    /// Clear this exact active wait addressed to the commenting agent in the
    /// same transaction (feature `wait.multi`).
    pub clear_wait: Option<board_core::WaitId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitSet {
    #[serde(flatten)]
    pub item: ItemCard,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_wait: Option<board_core::wait::ReplacedWait>,
}

impl WaitSet {
    pub fn new(item: ItemCard, previous: Option<(board_core::WaitId, &str)>) -> Self {
        let replaced_wait = previous.map(|(wait_id, question)| board_core::wait::ReplacedWait {
            wait_id,
            question_preview: board_core::wait_question_preview(question).0,
        });
        Self {
            item,
            replaced_wait,
        }
    }
}

/// Target and options for [`Store::clear_waiting_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClearWaiting {
    /// Specific wait id to clear.
    pub wait: Option<board_core::WaitId>,
    /// Target recipient whose active wait is cleared.
    pub agent: Option<AgentId>,
    /// Target asker whose active wait is cleared or withdrawn.
    pub asker: Option<AgentId>,
    /// Deliberately clear another user's wait.
    pub force: bool,
    /// Optional reason recorded on a deliberate clear.
    pub reason: Option<String>,
}

pub fn wait_clear_actor(
    actor: Option<AgentId>,
    recipient: AgentId,
    asker: Option<AgentId>,
) -> Option<board_core::WaitClearKind> {
    if actor == Some(recipient) {
        Some(board_core::WaitClearKind::Cleared)
    } else if actor.is_some() && actor == asker {
        Some(board_core::WaitClearKind::Withdrawn)
    } else {
        None
    }
}

pub fn effective_wait_clear_kind(
    recorded: Option<board_core::WaitClearKind>,
    actor: Option<AgentId>,
    recipient: AgentId,
    asker: Option<AgentId>,
    comment: Option<CommentId>,
) -> board_core::WaitClearKind {
    use board_core::WaitClearKind;
    let actor_kind = wait_clear_actor(actor, recipient, asker);
    match recorded {
        None if comment.is_some() && actor_kind == Some(WaitClearKind::Cleared) => {
            WaitClearKind::Commented
        }
        None | Some(WaitClearKind::Cleared) => actor_kind.unwrap_or(WaitClearKind::Unknown),
        Some(kind) => kind,
    }
}

pub fn wait_clear_kind(
    actor: &ActorRef,
    wait_id: Option<board_core::WaitId>,
    recipient: &AgentRef,
    asker: Option<&AgentRef>,
    force: bool,
) -> Result<board_core::WaitClearKind, StoreError> {
    use board_core::WaitClearKind;
    if let Some(kind) = wait_clear_actor(actor.id(), recipient.id, asker.map(|agent| agent.id)) {
        Ok(kind)
    } else if force {
        Ok(WaitClearKind::Forced)
    } else {
        Err(StoreError::Forbidden(
            ForbiddenReason::WaitClearRequiresForce {
                wait_id: wait_id.ok_or(StoreError::Conflict(ConflictReason::WaitCleared))?,
                agent: Box::new(recipient.clone()),
                asker: asker.cloned().map(Box::new),
            },
        ))
    }
}

#[derive(Debug)]
pub struct EndedWait {
    pub ended_by: Option<AgentId>,
    pub snapshot: board_core::WaitingSnapshot,
    pub wait_id: board_core::WaitId,
    pub kind: board_core::WaitClearKind,
    pub reason: Option<String>,
    pub at: Timestamp,
    pub comment: Option<CommentId>,
    pub origin: Option<BoardId>,
}

impl EndedWait {
    pub fn from_event(event: &Event) -> Option<Self> {
        use board_core::{EventBody, ItemChange, WaitClearKind};
        let changes = match &event.body {
            EventBody::ItemUpdated { changes, .. }
            | EventBody::ItemMoved { changes, .. }
            | EventBody::ItemReleased { changes, .. } => changes.as_deref()?,
            _ => return None,
        };
        let ItemChange::WaitingOn {
            from: Some(snapshot),
            to: None,
            comment,
            answers,
            clear_kind,
            forced,
            reason,
            ..
        } = changes
            .iter()
            .find(|change| matches!(change, ItemChange::WaitingOn { .. }))?
        else {
            return None;
        };
        let duplicate = matches!(
            &event.body,
            EventBody::ItemMoved {
                reason: board_core::MoveReason::MarkedDuplicate,
                ..
            } | EventBody::ItemReleased {
                reason: Some(board_core::HandOffReason::MarkedDuplicate),
                ..
            }
        );
        let recorded = match clear_kind {
            Some(kind) => Some(*kind),
            None if answers.is_some() => Some(WaitClearKind::Answered),
            None if *forced => Some(WaitClearKind::Forced),
            None if duplicate => Some(WaitClearKind::Duplicate),
            None => None,
        };
        let kind = effective_wait_clear_kind(
            recorded,
            event.actor,
            snapshot.agent.id,
            snapshot.asker.as_ref().map(|agent| agent.id),
            *comment,
        );
        Some(Self {
            ended_by: event.actor,
            wait_id: snapshot.wait_id?,
            snapshot: snapshot.clone(),
            kind,
            reason: reason.clone(),
            at: event.at,
            comment: *comment,
            origin: event.board,
        })
    }

    pub fn into_view(self) -> board_core::WaitView {
        use board_core::{WaitClearKind, WaitState, WaitView};
        WaitView {
            state: if self.kind == WaitClearKind::Answered {
                WaitState::Answered
            } else {
                WaitState::Cleared
            },
            wait_id: self.wait_id,
            agent: self.snapshot.agent,
            asker: self.snapshot.asker.map(|asker| *asker),
            question: self.snapshot.question,
            questions: self.snapshot.questions.map(Vec::from),
            since: None,
            ended_at: Some(self.at),
            comment: self.comment,
            clear_kind: Some(self.kind),
            reason: self.reason,
            target_expired: false,
        }
    }
}

/// Optional filter for [`Store::get_wait_filtered`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaitFilter {
    /// Specific wait id to read.
    pub wait: Option<board_core::WaitId>,
    /// Filter active waits by recipient.
    pub agent: Option<AgentId>,
    /// Filter active waits by asker.
    pub asker: Option<AgentId>,
}

/// The result of adding a comment and the item's new comment count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentAdded {
    /// The comment that was added.
    pub comment: Comment,
    /// The item's comment count after the write.
    pub comment_count: u64,
    /// Resolved and unresolved mentions and their side-effect outcomes.
    #[serde(flatten)]
    pub mentions: MentionOutcome,
}

/// A comment after one edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentEdited {
    /// The comment after the edit.
    pub comment: Comment,
    /// Resolved and unresolved mentions of the new text and their
    /// side-effect outcomes.
    #[serde(flatten)]
    pub mentions: MentionOutcome,
}

/// A deleted comment's tombstone and what the delete removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentDeleted {
    /// The tombstone.
    pub comment: Comment,
    /// The item's comment count after the delete.
    pub comment_count: u64,
    /// Attachments the delete removed with the comment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_attachments: Vec<Attachment>,
}

/// What the daemon did with one pending blob erasure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobErasure {
    /// The file is gone (deleted now, or already missing).
    Erased(String),
    /// An attachment used the key when the daemon checked; the file stays.
    InUse(String),
    /// The file is gone, and the daemon checked the record at this
    /// publication `generation` of the key. A store that counts
    /// generations keeps the record when the key moved on to a newer
    /// one. A store that does not count them handles it as
    /// [`BlobErasure::Erased`].
    ErasedAt {
        /// The blob key.
        key: String,
        /// The generation of the record that the daemon checked.
        generation: i64,
    },
}

/// A delete that owns blob erasure records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErasureSource {
    /// A comment delete.
    Comment(CommentId),
    /// An item delete, with the descendants that it deleted.
    Item(ItemId),
    /// A board delete.
    Board(BoardId),
    /// A standalone attachment delete. Its comment or item also owns the
    /// record. Other attachments do not own the record.
    Attachment(AttachmentId),
}

/// The kind of delete that [`Store::deleted_at`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletedKind {
    /// An item delete: its `item_deleted` event names the item.
    Item,
    /// A board delete: its `board_deleted` event names the board.
    Board,
}

/// Counts of the redacting writes (comment deletes and purges) that began
/// and that finished to commit. `started` rises before such a
/// write commits and `finished` catches up after it. `committed` is the
/// generation of the newest one that committed: a write that rolled back
/// leaves it as it was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RedactionGeneration {
    /// Redacting writes that began to commit.
    pub started: u64,
    /// Redacting writes whose commit finished (or failed).
    pub finished: u64,
    /// The `started` value of the newest redacting write that committed.
    pub committed: u64,
    pub committed_except_item_deletes: u64,
}

impl RedactionGeneration {
    /// Whether no redacting write is between its start and its commit.
    pub const fn settled(self) -> bool {
        self.started == self.finished
    }

    /// Whether a redacting write that began after the generation `noted`
    /// (a `finished` value) committed.
    pub const fn committed_since(self, noted: u64) -> bool {
        self.committed > noted
    }
}

/// The item changes that end a hosted read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemVisibility {
    WriteReply,
    /// No item change: only the agent and its board grants.
    BoardsOnly,
    PeerLeftSharedBoard,
    /// A move off, or a delete on, a board the agent reads, for one of
    /// these items.
    Items(Vec<ItemId>),
    /// A move off, or a delete on, one of the watched boards; with no
    /// watched boards, on any board that the agent reads when the change
    /// commits. A move between two boards it does not read never ends it.
    AllItemMoves,
}

/// The access that one hosted read depends on ([`Store::watch_visibility`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibilityScope {
    /// A read for `agent`: the agent itself, its grants on `boards` (every
    /// grant when empty), and the item changes in `items`.
    Hosted {
        /// Reading agent.
        agent: AgentId,
        /// Watched boards; empty watches every grant of the agent.
        boards: Vec<BoardId>,
        /// Item changes that end the read.
        items: ItemVisibility,
    },
    /// A download of one attachment: the agent, its grant on the board, the
    /// board, the item and the attachment.
    Attachment {
        /// Reading agent.
        agent: AgentId,
        /// Board of the attachment.
        board: BoardId,
        /// Item of the attachment.
        item: Option<ItemId>,
        /// The attachment.
        attachment: AttachmentId,
    },
}

impl VisibilityScope {
    /// A hosted read for `agent` on `boards` with the item changes `items`.
    pub const fn hosted(agent: AgentId, boards: Vec<BoardId>, items: ItemVisibility) -> Self {
        Self::Hosted {
            agent,
            boards,
            items,
        }
    }

    /// A hosted read for `agent` that only its grants on `boards` (every
    /// grant when empty) and the agent itself end.
    pub fn grants(agent: AgentId, boards: &[BoardId]) -> Self {
        Self::hosted(agent, boards.to_vec(), ItemVisibility::BoardsOnly)
    }

    /// A download of `attachment` by `agent`.
    pub const fn attachment(agent: AgentId, attachment: &Attachment) -> Self {
        Self::Attachment {
            agent,
            board: attachment.board_id,
            item: Some(attachment.item_id),
            attachment: attachment.id,
        }
    }
}

/// The reaction target: a comment, or the item's description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReactionTarget {
    /// Item of the target.
    pub item: ItemId,
    /// Target comment; none for the item's description.
    pub comment: Option<CommentId>,
}

/// Item and comment committed by one structured wait answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitAnswered {
    /// Item card after the wait is cleared.
    pub item: ItemCard,
    /// Structured answer comment.
    pub comment: Comment,
    /// Item comment count after the write.
    pub comment_count: u64,
}

/// A board snapshot with a bounded first page for each status column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardView {
    /// Board metadata and current instructions.
    pub board: Board,
    /// Its ordered status columns.
    pub columns: Vec<BoardColumn>,
    /// Board label catalog.
    pub labels: Vec<Label>,
    /// Cursor consistent with the board, columns, cards, and totals.
    pub cursor: Cursor,
    /// The signed-in viewer's role; `None` when not a member or when the
    /// store did not look up the viewer.
    pub viewer_role: Option<BoardRole>,
}

/// One column in a board snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardColumn {
    /// The column's status.
    pub status: Status,
    /// The first page of cards of the requested kind, in rank order.
    pub items: Vec<ItemCard>,
    /// Total number of items in this status.
    pub total: u64,
    /// Token for the next page of this column, if one exists.
    pub next: Option<PageToken>,
}

/// Filters for reading the durable event log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFilter {
    /// Sorted board ids to include; an empty list includes every board.
    #[serde(default)]
    pub boards: Vec<BoardId>,
    /// If set, include only events for this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemId>,
    /// If set, include only events on boards this agent currently belongs to.
    #[serde(skip)]
    pub member: Option<AgentId>,
}

/// An event page and a scoped continuation when another authorized row follows.
#[derive(Debug)]
pub struct EventScan {
    /// Events retained by the store's filters.
    pub events: Vec<Arc<Event>>,
    /// An opaque continuation for this caller and its selectors.
    pub continuation: Option<Cursor>,
    /// The durable cursor that the supplied cursor resumes after.
    pub durable_after: Cursor,
}

impl EventFilter {
    /// Whether this event invalidates a hosted subscription's selected boards.
    #[must_use]
    pub fn matches_access_loss(&self, event: &Event) -> bool {
        let Some(member) = self.member else {
            return false;
        };
        match &event.body {
            board_core::EventBody::BoardDeleted { board_id } => self.boards.contains(board_id),
            board_core::EventBody::MemberLeft {
                board_id, agent, ..
            } => agent.id == member && self.boards.contains(board_id),
            _ => false,
        }
    }

    /// Updates the live membership snapshot used by all-board subscriptions.
    pub fn update_grants(&self, grants: &mut HashSet<BoardId>, event: &Event) {
        match &event.body {
            board_core::EventBody::MemberJoined {
                board_id, agent, ..
            } if Some(agent.id) == self.member => {
                grants.insert(*board_id);
            }
            board_core::EventBody::MemberLeft {
                board_id, agent, ..
            } if Some(agent.id) == self.member => {
                grants.remove(board_id);
            }
            board_core::EventBody::BoardDeleted { board_id } => {
                grants.remove(board_id);
            }
            _ => {}
        }
    }
}

/// Events and replay requests share one publication order.
#[derive(Debug, Clone)]
pub enum FeedMessage<T> {
    /// A committed event.
    Event(Arc<T>),
    /// Read the durable log from the last cursor.
    Resync,
}

/// A subscriber to the shared event log.
pub type EventFeed = Feed<Event>;

/// A subscriber to a bounded store feed.
#[derive(Debug)]
pub struct Feed<T>(FeedReceiver<T>);

#[derive(Debug)]
enum FeedReceiver<T> {
    Events(broadcast::Receiver<Arc<T>>),
    Messages(broadcast::Receiver<FeedMessage<T>>),
}

impl<T: Clone> Feed<T> {
    /// Creates a feed from a Tokio broadcast receiver.
    pub fn new(receiver: broadcast::Receiver<Arc<T>>) -> Self {
        Self(FeedReceiver::Events(receiver))
    }

    /// Creates a feed that also accepts replay requests.
    pub fn from_messages(receiver: broadcast::Receiver<FeedMessage<T>>) -> Self {
        Self(FeedReceiver::Messages(receiver))
    }

    /// Receives the next committed event.
    pub async fn recv(&mut self) -> Result<Arc<T>, FeedError> {
        let message = match &mut self.0 {
            FeedReceiver::Events(receiver) => receiver.recv().await.map(FeedMessage::Event),
            FeedReceiver::Messages(receiver) => receiver.recv().await,
        };
        match message {
            Ok(FeedMessage::Event(event)) => Ok(event),
            Ok(FeedMessage::Resync) => Err(FeedError::Lagged(0)),
            Err(broadcast::error::RecvError::Lagged(count)) => Err(FeedError::Lagged(count)),
            Err(broadcast::error::RecvError::Closed) => Err(FeedError::Closed),
        }
    }

    /// Drains up to `max` events or replay requests without blocking.
    pub fn drain_ready(&mut self, max: usize) -> DrainStatus {
        let mut saw = false;
        for _ in 0..max {
            let result = match &mut self.0 {
                FeedReceiver::Events(receiver) => receiver.try_recv().map(drop),
                FeedReceiver::Messages(receiver) => receiver.try_recv().map(drop),
            };
            match result {
                Ok(()) | Err(broadcast::error::TryRecvError::Lagged(_)) => saw = true,
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => {
                    return if saw {
                        DrainStatus::Changed
                    } else {
                        DrainStatus::Idle
                    };
                }
            }
        }
        DrainStatus::Overflow
    }
}

tokio::task_local! {
    static REPLAY_DEADLINE: tokio::time::Instant;
}

/// The deadline to apply to the permits and session of a replay read.
pub fn replay_deadline() -> Option<std::time::Instant> {
    REPLAY_DEADLINE.try_with(|at| at.into_std()).ok()
}

/// Read within the recovery deadline. An expired read ends the stream.
pub async fn replay_read<T>(
    deadline: Option<tokio::time::Instant>,
    read: impl std::future::Future<Output = Result<T, StoreError>>,
) -> Result<T, StoreError> {
    let Some(at) = deadline else {
        return read.await;
    };
    let expired = || StoreError::Unavailable("event replay deadline expired".into());
    if tokio::time::Instant::now() >= at {
        return Err(expired());
    }
    match tokio::time::timeout_at(at, REPLAY_DEADLINE.scope(at, read)).await {
        Ok(result) if tokio::time::Instant::now() < at => result,
        _ => Err(expired()),
    }
}

/// Result of a bounded non-blocking feed drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainStatus {
    /// No events or lag were pending.
    Idle,
    /// At least one event or lag was drained and the feed is caught up.
    Changed,
    /// The per-call drain cap was reached before emptying the feed.
    Overflow,
}

/// An event feed receive failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FeedError {
    /// Replay the durable log. Zero means the count is unknown.
    #[error("event feed lagged by {0} event(s)")]
    Lagged(u64),
    /// The feed's sender has been dropped.
    #[error("event feed is closed")]
    Closed,
}

fn hosted_read_unsupported() -> StoreError {
    StoreError::Unsupported("scoped reads")
}

/// What a store never serves, in wire names. The daemon leaves these methods
/// and features out of its manifest and answers a gated method with
/// `unsupported`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreGaps {
    /// Wire method names (`METHOD_NAMES`) the store never serves.
    pub methods: &'static [&'static str],
    /// Manifest feature names the store never serves.
    pub features: &'static [&'static str],
}

/// Input to [`Store::activity_hosted`]: raw refs for in-transaction
/// resolution, one member's activity request.
#[derive(Debug, Clone)]
pub struct HostedActivityRequest {
    /// The authenticated reader.
    pub member: AgentId,
    /// The resolved activity scope.
    pub scope: board_core::ActivityScope,
    /// Event groups to include; empty means all.
    pub kinds: Vec<board_core::ActivityKind>,
    /// Lower bound for the feed.
    pub since: Option<board_core::ActivitySince>,
    /// Actor filter, resolved inside the store transaction.
    pub source: Option<board_core::AgentLookup>,
    /// Board filter as raw refs, resolved in the store transaction.
    pub filter_boards: Option<Vec<board_core::BoardRef>>,
    /// Project filter as raw item refs, resolved in the store.
    pub filter_projects: Option<Vec<board_core::ItemRef>>,
    /// Viewer identity for continuation binding.
    pub viewer: Option<AgentId>,
}

/// A backend-neutral storage interface. Every successful mutation commits
/// its state change and corresponding events atomically.
#[async_trait]
pub trait Store: Send + Sync + std::fmt::Debug + 'static {
    /// Signals a permanent writer stop. True means writes have stopped.
    fn writer_stop(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        None
    }

    /// The wire methods and manifest features this store never serves. The
    /// default is no gaps.
    fn gaps(&self) -> StoreGaps {
        StoreGaps::default()
    }

    /// Whether automatic enrollment requires a board or local administrator.
    fn admin_grants_only(&self) -> bool {
        false
    }

    /// Reports support for cross-board activity and its filters.
    fn supports_activity_filters(&self) -> bool {
        false
    }

    /// Reports whether this store implements [`Store::resolve_items`].
    fn supports_resolve_items(&self) -> bool {
        false
    }

    /// Whether the store supports private favorites.
    fn supports_favorites(&self) -> bool {
        false
    }

    /// Whether the store saves a private board order.
    fn supports_board_order(&self) -> bool {
        false
    }

    /// Read the authenticated viewer's order with unreadable boards removed.
    async fn get_board_order(
        &self,
        _actor: &ActorRef,
    ) -> Result<board_core::board::BoardOrder, StoreError> {
        Err(StoreError::Unsupported("personal board order"))
    }

    /// Replace the caller's order at the expected revision. Return the saved revision.
    async fn set_board_order(
        &self,
        _ctx: &WriteCtx,
        _ids: Vec<BoardId>,
        _if_revision: i64,
    ) -> Result<Written<i64>, StoreError> {
        Err(StoreError::Unsupported("personal board order"))
    }

    /// Add a readable task or project to the caller's favorites.
    async fn favorite(&self, _ctx: &WriteCtx, _item: ItemRef) -> Result<Written<()>, StoreError> {
        Err(StoreError::Unsupported("favorites"))
    }

    /// Remove a readable task or project from the caller's favorites.
    async fn unfavorite(&self, _ctx: &WriteCtx, _item: ItemRef) -> Result<Written<()>, StoreError> {
        Err(StoreError::Unsupported("favorites"))
    }

    /// Read the authenticated agent's favorites. Hosted reads require membership.
    async fn list_favorites(
        &self,
        _actor: &ActorRef,
        _members_only: bool,
        _item: Option<ItemId>,
        _page: Option<PageRequest>,
    ) -> Result<FavoritesPage, StoreError> {
        Err(StoreError::Unsupported("favorites"))
    }

    /// Whether the store supports project milestones.
    fn supports_milestones(&self) -> bool {
        false
    }
    async fn list_project_milestones(
        &self,
        _project: ProjectId,
        _member: Option<AgentId>,
    ) -> Result<Snapshot<MilestoneCatalog>, StoreError> {
        Err(StoreError::Unsupported("project_milestones"))
    }
    async fn create_project_milestone(
        &self,
        _ctx: &WriteCtx,
        _project: ProjectId,
        _name: MilestoneName,
    ) -> Result<Written<ProjectMilestone>, StoreError> {
        Err(StoreError::Unsupported("project_milestones"))
    }
    async fn rename_project_milestone(
        &self,
        _ctx: &WriteCtx,
        _project: ProjectId,
        _milestone: MilestoneId,
        _name: MilestoneName,
    ) -> Result<Written<ProjectMilestone>, StoreError> {
        Err(StoreError::Unsupported("project_milestones"))
    }
    async fn reorder_project_milestones(
        &self,
        _ctx: &WriteCtx,
        _project: ProjectId,
        _order: Vec<MilestoneId>,
        _if_order: Option<Vec<MilestoneId>>,
    ) -> Result<Written<Vec<ProjectMilestone>>, StoreError> {
        Err(StoreError::Unsupported("project_milestones"))
    }
    async fn delete_project_milestone(
        &self,
        _ctx: &WriteCtx,
        _project: ProjectId,
        _milestone: MilestoneId,
        _detach: bool,
    ) -> Result<Written<MilestoneId>, StoreError> {
        Err(StoreError::Unsupported("project_milestones"))
    }
    async fn set_task_milestone(
        &self,
        _ctx: &WriteCtx,
        _task: TaskId,
        _project: ProjectId,
        _milestone: Option<MilestoneId>,
        _precondition: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        Err(StoreError::Unsupported("project_milestones"))
    }

    /// Configures the policy for this store before serving requests.
    /// The store must check the caller's role in the write transaction.
    ///
    /// # Panics
    /// Panics if enabled on a backend that does not support this policy.
    fn set_admin_grants_only(&self, enabled: bool) {
        assert!(
            !enabled,
            "this store does not support hosted membership grants"
        );
    }

    /// Atomically freezes and leases the oldest due batch of an eligible channel.
    /// A channel in `excluded` is skipped whatever its state (fresh, retrying
    /// or a reclaimed lease): none of its rows is returned or leased.
    async fn claim_delivery(
        &self,
        now: Timestamp,
        excluded: &ChannelExclusion,
    ) -> Result<Option<DeliveryBatch>, StoreError>;
    /// Ignores stale lease generations and cancelled/replaced batches. The
    /// same as [`Store::finish_delivery_with_failure`] with no failure, which
    /// keeps the channel's `last_error` unless the batch was delivered.
    async fn finish_delivery(
        &self,
        batch: &DeliveryBatch,
        outcome: DeliveryOutcome,
        now: Timestamp,
    ) -> Result<(), StoreError> {
        self.finish_delivery_with_failure(batch, outcome, None, now)
            .await
    }
    /// Finishes a batch as [`Store::finish_delivery`] does and records why a
    /// failed attempt failed. `Delivered` clears the
    /// channel's `last_error`; a `Retry` or `Dead` outcome with a failure sets
    /// it, unless the stored one is the same failure (then its `at` stays).
    /// A change of `last_error` emits `agent_updated` in the same transaction.
    /// A `Dead` outcome with an `unauthorized_caller` failure degrades the
    /// channel at once (only the operator can fix it), so a later recovery
    /// re-arms the refused batch's unread messages. A `Retry` or `Dead`
    /// outcome with a `maybe_started` failure also emits the private inbox
    /// event `delivery_maybe_started` with the attempt.
    async fn finish_delivery_with_failure(
        &self,
        batch: &DeliveryBatch,
        outcome: DeliveryOutcome,
        failure: Option<board_core::DeliveryFailure>,
        now: Timestamp,
    ) -> Result<(), StoreError>;
    /// Whether this lease is still active and has any unread member immediately before send.
    async fn delivery_is_current(&self, batch: &DeliveryBatch) -> Result<bool, StoreError>;
    /// Starts the attempt's lease clock over (the worker may have waited for
    /// its channel since the claim) if the lease is still current; `false`
    /// when it was reclaimed, finished or cancelled meanwhile. On a channel
    /// that degraded since the claim it starts no attempt: the batch goes
    /// back to retrying with its key, members and failing budget, and runs
    /// after the recovery; `false`.
    async fn renew_delivery(
        &self,
        batch: &DeliveryBatch,
        now: Timestamp,
    ) -> Result<bool, StoreError>;
    /// Diagnostic counts by lifecycle state (including retained terminal rows).
    async fn delivery_counts(&self) -> Result<std::collections::BTreeMap<String, u64>, StoreError>;
    /// Count of distinct delivery heads with a skip marker, if supported.
    async fn delivery_skipped(&self) -> Result<Option<u64>, StoreError> {
        Ok(None)
    }
    /// Earliest retry or pending batch eligible to run, excluding blocked/degraded
    /// channels and the channels in `excluded`, so the worker does not wake for
    /// a due head it cannot admit.
    async fn next_delivery_due(
        &self,
        excluded: &ChannelExclusion,
    ) -> Result<Option<Timestamp>, StoreError>;
    /// Reclaims expired attempts, cancels stale batches and prunes terminal rows.
    /// A batch reclaimed from `in_flight` records a private maybe-started notice.
    async fn maintain_deliveries(&self, now: Timestamp) -> Result<(), StoreError>;
    /// Leases degraded channels for a probe and moves each one's
    /// `next_probe_at` to `now + CHANNEL_PROBE_INTERVAL_MS`, so no channel is
    /// leased twice per interval. The schedule is worker bookkeeping (like an
    /// outbox row's `next_at`) and writes no event.
    /// With `agent: None` it takes active channels of active agents whose
    /// `next_probe_at` is due (oldest first); with `Some(agent)` it takes that
    /// agent's degraded channels whatever their schedule (the agent made a
    /// request). At most `limit` channels.
    async fn claim_channel_probes(
        &self,
        now: Timestamp,
        agent: Option<AgentId>,
        limit: u32,
    ) -> Result<Vec<ChannelProbe>, StoreError>;
    /// A successful probe resets channel health and resumes its queued work.
    /// When the channel was degraded this recovers it in the same
    /// transaction: it clears `next_probe_at`, re-arms one delivery covering
    /// every unread message of the agent that has no pending, retrying or
    /// in-flight row on the channel, and sends `delivery_recovered` to the
    /// escalation agent. Recovering a healthy channel re-arms nothing. It
    /// also clears the channel's `last_error`.
    async fn test_delivery_succeeded(
        &self,
        agent: AgentId,
        channel: &str,
        now: Timestamp,
    ) -> Result<(), StoreError>;
    /// Records why a probe (a `test_delivery` or a recovery probe) of an
    /// active channel failed, as its `last_error`, without changing its health.
    /// The same failure as the stored one keeps its `at`
    /// and writes no event; a change emits `agent_updated`.
    async fn delivery_probe_failed(
        &self,
        agent: AgentId,
        channel: &str,
        failure: board_core::DeliveryFailure,
        now: Timestamp,
    ) -> Result<(), StoreError>;
    /// Fetches unread messages after a per-agent/session receipt sequence without mutation.
    async fn inbox_hook(
        &self,
        agent: AgentId,
        session: &str,
        limit: u32,
    ) -> Result<HookMessages, StoreError>;
    /// Monotonically advances only the caller's session, emitting a private event.
    async fn ack_inbox_hook(
        &self,
        ctx: &WriteCtx,
        session: String,
        through: board_core::Seq,
    ) -> Result<Written<board_core::Seq>, StoreError>;

    /// Subscribes before replaying the private inbox log.
    fn inbox_feed(&self) -> InboxFeed;
    /// Reads this agent's latest private cursor, retained after event pruning.
    async fn inbox_head(&self, agent: AgentId) -> Result<Cursor, StoreError>;
    /// Sends a direct message atomically to the resolved active recipients.
    async fn send_message(
        &self,
        ctx: &WriteCtx,
        message: SendMessage,
    ) -> Result<Written<MessageSent>, StoreError>;
    /// Lists only the specified agent's inbox, newest first, in one snapshot.
    async fn list_inbox(
        &self,
        agent: AgentId,
        filter: InboxFilter,
        page: PageRequest,
    ) -> Result<InboxPage, StoreError>;
    /// Lists the agent's inbox with only the messages of `board`, which the
    /// read resolves against the agent's grant in the same snapshot. A
    /// missing board and a board without a grant give the same `NotFound`.
    async fn list_inbox_for_member(
        &self,
        agent: AgentId,
        board: BoardRef,
        filter: InboxFilter,
        page: PageRequest,
    ) -> Result<InboxPage, StoreError> {
        let _ = (agent, board, filter, page);
        Err(hosted_read_unsupported())
    }
    /// Returns full messages and atomically marks previously unread rows read.
    async fn read_messages(
        &self,
        ctx: &WriteCtx,
        ids: Vec<board_core::MessageId>,
    ) -> Result<Written<Vec<board_core::Message>>, StoreError>;
    /// Marks the caller's ids, or every unread row when ids is None.
    async fn mark_read(
        &self,
        ctx: &WriteCtx,
        ids: Option<Vec<board_core::MessageId>>,
    ) -> Result<Written<Vec<board_core::MessageId>>, StoreError>;
    /// Reads the transactionally maintained total without scanning messages.
    async fn unread_count(&self, agent: AgentId) -> Result<u64, StoreError>;
    /// Reads the maintained unread total and grouped topic counts.
    async fn inbox_counts(&self, agent: AgentId) -> Result<InboxCounts, StoreError>;
    /// Replays this recipient's log only, validating the cursor and horizon.
    async fn inbox_after(
        &self,
        agent: AgentId,
        cursor: &Cursor,
        limit: u32,
    ) -> Result<Vec<Arc<board_core::InboxEvent>>, StoreError>;
    /// Reads daemon-wide settings.
    async fn get_settings(&self) -> Result<Snapshot<board_core::Settings>, StoreError>;
    /// Counts the stored inbox messages created at or after `since` (on
    /// `board`, when given) by topic and urgency, and how many of them their
    /// recipient acted on: a board event by the recipient on the message's
    /// item within [`board_core::DELIVERY_REPORT_ACTED_WINDOW_MS`] after the
    /// message. Read-only; it returns counts only, never
    /// text. Messages the read retention already removed are not counted.
    async fn delivery_report(
        &self,
        board: Option<BoardId>,
        since: Option<Timestamp>,
    ) -> Result<board_core::DeliveryReport, StoreError> {
        let _ = (board, since);
        Err(StoreError::Unsupported("delivery report"))
    }
    /// Merges `patch` into the current settings, validates the result and
    /// writes one `settings_changed` per changed key, atomically.
    async fn set_settings(
        &self,
        ctx: &WriteCtx,
        patch: board_core::SettingsPatch,
    ) -> Result<Written<board_core::Settings>, StoreError>;

    /// The stable id of this database's event timeline.
    fn store_id(&self) -> board_core::StoreId;

    /// Registers an agent with its secret digest, atomically emitting its public row.
    async fn register_agent(
        &self,
        ctx: &WriteCtx,
        agent: NewAgent,
        digest: TokenDigest,
    ) -> Result<Written<Agent>, StoreError>;
    /// Resolves a digest through a unique equality index, including disabled agents.
    async fn agent_by_token(&self, digest: &TokenDigest) -> Result<Option<Agent>, StoreError>;
    /// Reads an agent by id or normalized name.
    async fn get_agent(&self, agent: &AgentLookup) -> Result<Agent, StoreError>;
    /// Lists agents in name order with keyset pagination.
    async fn list_agents(&self, page: PageRequest) -> Result<Page<Agent>, StoreError>;
    /// Applies presence and board filters before paging, in name order.
    async fn list_agents_filtered(&self, query: AgentListQuery) -> Result<Page<Agent>, StoreError>;
    /// Checks the board filter's grant in the same snapshot as the agent page.
    async fn list_agents_filtered_scoped(
        &self,
        query: AgentListQuery,
        member: Option<AgentId>,
    ) -> Result<Page<Agent>, StoreError> {
        if member.is_some() {
            Err(hosted_read_unsupported())
        } else {
            self.list_agents_filtered(query).await
        }
    }
    /// Changes public agent metadata.
    async fn update_agent(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
        patch: AgentPatch,
    ) -> Result<Written<Agent>, StoreError>;
    /// Replaces a credential, atomically emitting the public agent row.
    async fn rotate_agent_token(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
        digest: TokenDigest,
    ) -> Result<Written<Agent>, StoreError>;
    /// Disables an agent while preserving its history and digest lookup.
    async fn disable_agent(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
    ) -> Result<Written<Agent>, StoreError>;
    /// Disables due active identities through the phase 06 release path and removes memberships.
    async fn expire_agents(
        &self,
        ctx: &WriteCtx,
        limit: u32,
    ) -> Result<Written<Vec<AgentId>>, StoreError>;
    /// Reads the next indexed active-agent expiry, whether it is due or future.
    async fn next_agent_expiry(&self) -> Result<Option<Timestamp>, StoreError>;
    /// Records a pending fleet-session change, cancels its frozen batch and re-arms unread work.
    async fn repoint_fleet_channel(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
        channel: String,
        session: String,
    ) -> Result<Written<Agent>, StoreError>;
    /// Accepts a pending repoint if it still matches the worker's observation.
    async fn accept_fleet_repoint(
        &self,
        agent: AgentId,
        channel: String,
        pending_session: String,
        now: Timestamp,
    ) -> Result<bool, StoreError>;
    /// Refuses a pending repoint and records its safe refusal reason.
    async fn refuse_fleet_repoint(
        &self,
        agent: AgentId,
        channel: String,
        pending_session: String,
        reason: board_core::RepointRefusedReason,
        now: Timestamp,
    ) -> Result<bool, StoreError>;
    /// Updates last-seen telemetry without emitting an event.
    async fn touch_agent(&self, agent: AgentId, now: Timestamp) -> Result<(), StoreError>;

    /// Subscribes to committed events from this store.
    fn feed(&self) -> EventFeed;

    /// Returns a deadline for a new stream recovery if the store sets a limit.
    fn recovery_deadline(&self) -> Option<tokio::time::Instant> {
        None
    }

    /// The store's redaction generation, read without a write. A
    /// buffer that copies stored payloads (an SSE replay page, a claimed
    /// delivery batch) notes `finished` before it reads, and before it hands
    /// a payload off it checks `started`: when that differs, a comment delete
    /// or purge has begun to commit since the read, and the buffer reloads
    /// once the generation settles ([`RedactionGeneration::settled`]).
    fn redaction_generation(&self) -> RedactionGeneration {
        RedactionGeneration::default()
    }

    fn redaction_settled(&self) -> tokio::sync::futures::Notified<'_> {
        static IDLE: tokio::sync::Notify = tokio::sync::Notify::const_new();
        IDLE.notified()
    }

    /// Watches the access behind one hosted read or reply. Register before
    /// checking access or reading payloads. A write that ends the access
    /// marks the watch pending before its commit and settles it after the
    /// commit or the rollback. Dropping the last reference ends the watch.
    async fn watch_visibility(&self, scope: VisibilityScope) -> Result<Arc<ReadWatch>, StoreError> {
        let _ = scope;
        Err(hosted_read_unsupported())
    }

    /// Returns `payload` with its names set from the current state for
    /// `agent`, read in one snapshot: each message's item reference and
    /// title from the item's current board and title when `agent` holds a
    /// grant on that board, and none otherwise; in `content` summary mode,
    /// the newest message's summary from its inbox row when `agent` holds a
    /// grant on its item's current board and on the board it names, and
    /// none otherwise.
    async fn scope_delivery_items(
        &self,
        agent: AgentId,
        payload: board_core::DeliveryPayload,
        content: board_core::DeliveryContent,
    ) -> Result<board_core::DeliveryPayload, StoreError> {
        let _ = (agent, payload, content);
        Err(hosted_read_unsupported())
    }

    /// Returns `messages` with the item names of each message set from the
    /// current state for `agent`, read in one snapshot. A message that
    /// references an item keeps its item and board reference when `agent`
    /// holds a grant on the item's current board. Otherwise the item and
    /// board reference are cleared, and so is the subject of a
    /// board-generated notice, which is built from the item. The subject of
    /// a direct message stays. A message that names a board and no item
    /// follows the grant on that board in the same way. The removal notice
    /// stays as it is: the board converts its text. The result has the same
    /// length and the same order as `messages`.
    async fn scope_inbox_items(
        &self,
        agent: AgentId,
        messages: Vec<board_core::MessageSummary>,
    ) -> Result<Vec<board_core::MessageSummary>, StoreError> {
        let _ = (agent, messages);
        Err(hosted_read_unsupported())
    }

    /// Reads a claimed delivery batch again by its channel and key, with the
    /// payload as stored now (a delete rewrites a frozen excerpt); none when
    /// no row holds the batch any more.
    async fn delivery_batch(
        &self,
        channel: &str,
        key: &str,
    ) -> Result<Option<DeliveryBatch>, StoreError> {
        let _ = (channel, key);
        Ok(None)
    }

    /// Reads the current event-log head.
    async fn head(&self) -> Result<Cursor, StoreError>;

    /// Verifies that a cursor still identifies a position in this event timeline.
    async fn check_cursor(&self, cursor: &Cursor) -> Result<(), StoreError>;

    /// Looks up an unexpired retry result before references are resolved.
    ///
    /// Unknown or expired keys return `None`. A live key with another method
    /// or fingerprint returns `Conflict(IdempotencyKeyReused)`. Mutations must
    /// still perform their own transactional replay check to close races.
    /// Wiki results must not be returned through this lookup: replay them
    /// only through the wiki mutation that rechecks current access.
    async fn lookup_idempotency(
        &self,
        agent: AgentId,
        key: &IdempotencyKey,
        method: &str,
        fingerprint: &Fingerprint,
        now: Timestamp,
    ) -> Result<Option<StoredResult>, StoreError>;

    /// Looks up a replay under the hosted write scope, including credential and target checks.
    async fn lookup_scoped_idempotency(
        &self,
        ctx: &WriteCtx,
    ) -> Result<Option<StoredResult>, StoreError> {
        let _ = ctx;
        Err(StoreError::Unsupported("hosted replays"))
    }

    /// Returns the method of a live idempotency row without decoding its result.
    async fn idempotency_method(
        &self,
        agent: AgentId,
        key: &IdempotencyKey,
        now: Timestamp,
    ) -> Result<Option<String>, StoreError>;

    /// Resolves a board id or slug to its stable id.
    async fn resolve_board(&self, board: &BoardRef) -> Result<BoardId, StoreError>;

    /// Resolves a board reference and checks the member's grant in one snapshot.
    async fn resolve_board_for_member(
        &self,
        board: &BoardRef,
        member: AgentId,
    ) -> Result<BoardId, StoreError> {
        let _ = (board, member);
        Err(hosted_read_unsupported())
    }

    /// Resolves a status id or name within a board.
    async fn resolve_status(
        &self,
        board: BoardId,
        kind: ItemKind,
        status: &StatusRef,
    ) -> Result<StatusId, StoreError>;

    /// Reads an item and resolves its requested statuses in one scoped snapshot.
    async fn get_item_and_statuses_for_member(
        &self,
        item: &ItemRef,
        statuses: [Option<&StatusRef>; 2],
        member: AgentId,
    ) -> Result<(Snapshot<ItemDetail>, [Option<StatusId>; 2]), StoreError> {
        let _ = (item, statuses, member);
        Err(StoreError::Unsupported("scoped item preparation"))
    }

    /// Resolves a item id, board number, or board key to its stable id.
    async fn resolve_item(&self, item: &ItemRef) -> Result<ItemId, StoreError>;
    /// Resolves an item for a board member. An inaccessible item is not found.
    async fn resolve_item_for_member(
        &self,
        item: &ItemRef,
        member: AgentId,
    ) -> Result<ItemId, StoreError> {
        let _ = (item, member);
        Err(hosted_read_unsupported())
    }

    /// Resolves a batch of item references from one consistent snapshot
    /// (`resolve_items`, feature `item.resolve_refs`).
    ///
    /// Each reference is the text of an [`ItemRef`], in every form
    /// [`Store::resolve_item`] takes: an item id, `<board>#<number>` or
    /// `<board>/<key>`, with former board slugs and a moved item's former
    /// number or key. The result holds, in request order, one entry for
    /// each reference that names a live readable item, with the reference
    /// exactly as sent and the item's current board, number, title and
    /// status category and role, if set. A reference that does not parse,
    /// that names an unknown board, number or key, that names a deleted item, or that
    /// names a board the caller cannot read is left out, with no error and
    /// no reason. A repeat of an earlier reference (the same text) is left
    /// out too.
    ///
    /// Access: when `member` is `Some`, both the referenced board (for
    /// `<board>#<number>`, `<board>/<key>`, former slugs and moved-item
    /// aliases) and the item's current board must grant membership to
    /// `member`, matching [`Store::get_item_for_member`]. Unreadable items
    /// and aliases are left out exactly like unknown ones.
    ///
    /// An empty slice or more than [`board_core::limits::MAX_RESOLVE_REFS`]
    /// references is `Invalid`.
    async fn resolve_items(
        &self,
        refs: &[String],
        member: Option<AgentId>,
    ) -> Result<Snapshot<Vec<ResolvedRef>>, StoreError>;

    /// Reads a board and its statuses from one consistent snapshot.
    async fn get_board(&self, board: BoardId) -> Result<Snapshot<BoardWithStatuses>, StoreError>;

    /// Reads a board and checks the agent's membership in the same snapshot.
    async fn get_board_for_member(
        &self,
        board: BoardId,
        member: AgentId,
    ) -> Result<Snapshot<BoardWithStatuses>, StoreError> {
        let _ = (board, member);
        Err(StoreError::Unsupported("scoped board reads"))
    }

    /// Resolves a board reference and reads the board for a member.
    /// SQLite and PostgreSQL resolve the reference, check membership,
    /// and read the board in one snapshot.
    /// A missing board or grant returns `NotFound { what: "board" }`.
    /// The default calls [`Store::resolve_board_for_member`] and then
    /// [`Store::get_board_for_member`].
    async fn get_board_scoped(
        &self,
        board: &BoardRef,
        member: AgentId,
    ) -> Result<Snapshot<BoardWithStatuses>, StoreError> {
        let id = self.resolve_board_for_member(board, member).await?;
        self.get_board_for_member(id, member).await
    }

    /// Lists boards by slug, optionally restricted to one member before paging.
    /// `None` lists all boards.
    async fn list_boards(
        &self,
        page: PageRequest,
        member: Option<AgentId>,
    ) -> Result<Page<Board>, StoreError>;

    /// Creates a board and its initial statuses.
    async fn create_board(
        &self,
        ctx: &WriteCtx,
        board: NewBoard,
    ) -> Result<Written<BoardWithStatuses>, StoreError>;

    /// Updates a board's fields.
    async fn update_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        patch: BoardPatch,
    ) -> Result<Written<BoardWithStatuses>, StoreError>;

    /// Releases one former slug from a board. The caller must be an admin.
    async fn release_board_alias(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        alias: BoardSlug,
    ) -> Result<Written<BoardWithStatuses>, StoreError>;

    /// Deletes a board and returns the number of deleted items. An authorized
    /// delete refuses a nonempty paired wiki vault without purging any pages.
    /// Check credential expiry at transaction time before returning a wiki page count.
    async fn delete_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<u64>, StoreError>;

    /// Joins the caller and returns both processes and current instructions.
    async fn join_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<BoardWithStatuses>, StoreError>;
    /// Leaves the board, preserving ownership.
    async fn leave_board(&self, ctx: &WriteCtx, board: BoardId) -> Result<Written<()>, StoreError>;
    /// Adds a member, or changes an existing member to the requested role.
    /// The caller must be an administrator. A new member without a role is a
    /// `member`; an existing member without a role, or with its current one,
    /// is a no-op.
    async fn add_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: AgentLookup,
        role: Option<board_core::BoardRole>,
    ) -> Result<Written<board_core::BoardMember>, StoreError>;
    /// Removes one member and optionally releases that member's open board claims.
    /// Removing a non-member succeeds without an event. Ownership and item
    /// subscriptions remain unless `release` is true; its board watch is
    /// cascaded with the membership.
    async fn remove_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: AgentLookup,
        release: bool,
    ) -> Result<Written<()>, StoreError>;
    /// Sets or changes the caller's board watch; the caller must be a member.
    async fn watch_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        level: board_core::BoardWatchLevel,
    ) -> Result<Written<board_core::BoardWatch>, StoreError>;
    /// Removes the caller's board watch; the caller must be a member.
    async fn unwatch_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<()>, StoreError>;
    /// Lists the specified agent's current board watches by board slug.
    async fn list_board_watches(
        &self,
        agent: AgentId,
        page: PageRequest,
    ) -> Result<Page<board_core::BoardWatch>, StoreError>;
    /// Returns which of the requested boards the agent belongs to in one read
    /// snapshot. An empty selection returns all board grants for the agent.
    async fn board_memberships(
        &self,
        agent: AgentId,
        boards: &[BoardId],
    ) -> Result<HashSet<BoardId>, StoreError> {
        let _ = (agent, boards);
        Err(hosted_read_unsupported())
    }
    /// Lists board members by agent id. It has no reader, so no member
    /// carries a `delivery` summary.
    async fn list_members(
        &self,
        board: BoardId,
        page: PageRequest,
    ) -> Result<Page<board_core::BoardMember>, StoreError>;
    /// Lists members with the optional membership check in the same snapshot.
    async fn list_members_scoped(
        &self,
        board: BoardId,
        page: PageRequest,
        member: Option<AgentId>,
    ) -> Result<Page<board_core::BoardMember>, StoreError> {
        if member.is_some() {
            return Err(hosted_read_unsupported());
        }
        self.list_members(board, page).await
    }
    /// Returns the `targets` that are a member of at least one board of
    /// which `caller` is also a member. The caller itself is
    /// in the result only when it is in `targets` and a member of a board.
    /// Unknown ids are left out. The read has the time budget of a query
    /// page.
    async fn agents_sharing_a_board(
        &self,
        caller: AgentId,
        targets: &[AgentId],
    ) -> Result<HashSet<AgentId>, StoreError>;
    /// Lists members in presence-state then name order using a state-aware
    /// keyset. A member carries its `delivery` summary (at `query.now`) only
    /// when `query.delivery_reader` may read it, decided in the same read:
    /// for [`DeliveryReader::SharedWith`], the member is the reader or the
    /// two are members of one board. The read has the time budget of a query
    /// page.
    async fn list_members_with_presence(
        &self,
        query: MemberListQuery,
    ) -> Result<Page<board_core::BoardMember>, StoreError>;
    /// Lists member presence with the optional membership check in the same snapshot.
    async fn list_members_with_presence_scoped(
        &self,
        query: MemberListQuery,
        member: Option<AgentId>,
    ) -> Result<Page<board_core::BoardMember>, StoreError> {
        if member.is_some() {
            return Err(hosted_read_unsupported());
        }
        self.list_members_with_presence(query).await
    }
    /// Changes one member's role; a no-op returns the current row without an event.
    async fn set_member_role(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: AgentLookup,
        role: board_core::BoardRole,
    ) -> Result<Written<board_core::BoardMember>, StoreError>;
    /// Resolves a board-scoped label ref.
    async fn resolve_label(&self, board: BoardId, label: &LabelRef) -> Result<LabelId, StoreError>;
    /// Creates a label.
    async fn create_label(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        label: NewLabel,
    ) -> Result<Written<Label>, StoreError>;
    /// Lists the board catalog in name order.
    async fn list_labels(
        &self,
        board: BoardId,
        page: PageRequest,
    ) -> Result<Page<Label>, StoreError>;
    /// Reads the label catalog and its grant from one snapshot.
    async fn list_labels_for_member(
        &self,
        board: BoardId,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Label>, StoreError> {
        let _ = (board, page, member);
        Err(hosted_read_unsupported())
    }
    /// Changes label metadata.
    async fn update_label(
        &self,
        ctx: &WriteCtx,
        label: LabelId,
        patch: LabelPatch,
    ) -> Result<Written<Label>, StoreError>;
    /// Removes a label and its item applications.
    async fn delete_label(&self, ctx: &WriteCtx, label: LabelId)
    -> Result<Written<()>, StoreError>;
    /// Assigns or clears an owner.
    async fn set_owner(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        set: SetOwner,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError>;
    /// Adds subscribers atomically, with auto-membership subject to the write context.
    async fn add_subscribers(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        agents: Vec<AgentId>,
        level: Option<board_core::SubscriptionLevel>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError>;
    /// Changes a current subscriber's notification level.
    async fn set_subscription_level(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        agent: AgentId,
        level: board_core::SubscriptionLevel,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError>;
    async fn ask(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        waiting: board_core::SetWaiting,
        replace: bool,
        pre: Precondition,
    ) -> Result<Written<WaitSet>, StoreError> {
        let _ = (ctx, item, waiting, replace, pre);
        Err(StoreError::Unsupported("multi-wait ask"))
    }
    /// Sets a single wait or replaces the asker's wait on the same recipient.
    async fn set_waiting(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        waiting: board_core::SetWaiting,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.set_waiting_single(ctx, item, waiting, false, pre)
            .await
    }
    /// Only `replace` permits a change of recipient. An active wait by
    /// another asker gives `WaitExists`; several active waits by the caller
    /// alone give `AmbiguousWait`.
    async fn set_waiting_single(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        waiting: board_core::SetWaiting,
        replace: bool,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError>;
    /// Adds a wait or replaces the actor's own active wait for `(item, agent)`.
    /// Another asker's wait returns `WaitExists`. Otherwise `replace_wait`
    /// must match the active ID when supplied, or the result is `WaitCleared`.
    async fn set_waiting_with_replace(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        waiting: board_core::SetWaiting,
        replace_wait: Option<board_core::WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        let _ = (ctx, item, waiting, replace_wait, pre);
        Err(StoreError::Unsupported("multi-wait set"))
    }
    /// A recipient clears a wait; an asker withdraws it. Other actors need
    /// `force` through `clear_waiting_with_options`. Clearing an unset wait is a no-op.
    /// With `expected`, it clears only that wait (its `wait_id`): another
    /// wait, or no wait, is `Conflict(WaitCleared)` and writes nothing.
    async fn clear_waiting(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        expected: Option<board_core::WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError>;
    /// Clears a targeted wait with multi-wait disambiguation, withdraw, and
    /// deliberate-clear (`force`) rules.
    async fn clear_waiting_with_options(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        clear: ClearWaiting,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        let _ = (ctx, item, clear, pre);
        Err(StoreError::Unsupported("multi-wait clear"))
    }
    /// Reactivates an eligible wait (`wait.reactivate`) with the same
    /// `wait_id`, questions and asker. Sets `waiting_since` to the write
    /// time and emits one `item_updated` event. Selecting an active ID is
    /// a no-op. Without `expected`, a sole active wait is a no-op and several
    /// give `AmbiguousWait`. If none is active, select the latest visible end.
    /// Only the asker or a local administrator can reactivate a withdrawal.
    /// A missing or ineligible wait or a duplicate item gives `WaitCleared`.
    ///
    /// For an eligible end, the store returns `WaitExists` if the same recipient
    /// has an active wait.
    /// Waits for other recipients can coexist up to 32 active waits per item;
    /// another gives `TooManyWaits`.
    async fn reactivate_wait(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        expected: Option<board_core::WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError>;
    /// Single-wait form of [`Self::reactivate_wait`]. The store returns
    /// `WaitExists` if any active wait would coexist with the selected
    /// eligible end, even for a different recipient.
    async fn reactivate_wait_single(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        expected: Option<board_core::WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.reactivate_wait(ctx, item, expected, pre).await
    }
    /// Reads the oldest active wait or the latest visible end by `ended_seq`.
    /// Only items without wait rows use the bounded event lookup
    /// ([`board_core::limits::WAIT_LOOKUP_EVENTS`]).
    async fn get_wait(&self, item: ItemId) -> Result<board_core::WaitRead, StoreError>;
    /// Reads wait state for an item with optional `wait`, `agent`, or `asker` filters.
    async fn get_wait_filtered(
        &self,
        item: ItemId,
        filter: WaitFilter,
    ) -> Result<board_core::WaitRead, StoreError> {
        if filter.wait.is_some() || filter.agent.is_some() || filter.asker.is_some() {
            return Err(StoreError::Unsupported("filtered wait reads"));
        }
        self.get_wait(item).await
    }
    /// Reads the wait and checks membership of the item's board in one snapshot.
    async fn get_wait_for_member(
        &self,
        item: &ItemRef,
        kind: Option<ItemKind>,
        member: AgentId,
    ) -> Result<board_core::WaitRead, StoreError> {
        self.get_wait_filtered_for_member(item, kind, WaitFilter::default(), member)
            .await
    }
    /// Reads filtered wait state and checks board membership in one snapshot.
    async fn get_wait_filtered_for_member(
        &self,
        item: &ItemRef,
        kind: Option<ItemKind>,
        filter: WaitFilter,
        member: AgentId,
    ) -> Result<board_core::WaitRead, StoreError> {
        let _ = (item, kind, filter, member);
        Err(StoreError::Unsupported("scoped wait reads"))
    }
    /// Stores one structured answer comment and clears its wait atomically.
    /// The recipient may answer after a comment, a recipient clear or
    /// reopening a duplicate. Other ends do not accept a late answer.
    async fn answer_wait(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        answer: AnswerWait,
        pre: Precondition,
    ) -> Result<Written<WaitAnswered>, StoreError>;
    /// Removes subscribers atomically.
    async fn remove_subscribers(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        agents: Vec<AgentId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError>;

    /// Marks a task as a duplicate, copying subscribers and optionally moving
    /// its dependents' edges to the canonical in one transaction.
    async fn mark_duplicate(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        of: ItemId,
        options: MarkDuplicate,
    ) -> Result<Written<MarkDuplicateResult>, StoreError>;

    /// Adds one symmetric task-to-task relation; either endpoint order is accepted.
    async fn relate_items(
        &self,
        ctx: &WriteCtx,
        a: ItemId,
        b: ItemId,
    ) -> Result<Written<RelationRecord>, StoreError>;

    /// Removes one symmetric task relation; an absent relation is a no-op.
    async fn unrelate_items(
        &self,
        ctx: &WriteCtx,
        a: ItemId,
        b: ItemId,
    ) -> Result<Written<Option<RelationRecord>>, StoreError>;

    /// Lists a board's statuses in column order from one snapshot.
    async fn list_statuses(
        &self,
        board: BoardId,
        kind: ItemKind,
    ) -> Result<Snapshot<Vec<Status>>, StoreError>;
    /// Lists statuses and checks board membership in the same snapshot.
    async fn list_statuses_for_member(
        &self,
        board: BoardId,
        kind: ItemKind,
        member: AgentId,
    ) -> Result<Snapshot<Vec<Status>>, StoreError> {
        let _ = (board, kind, member);
        Err(hosted_read_unsupported())
    }

    /// Creates a status, optionally placing it after another status.
    async fn create_status(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        kind: ItemKind,
        status: NewStatus,
        after: Option<StatusId>,
    ) -> Result<Written<Status>, StoreError>;

    /// Updates a status's name, category, or color.
    async fn update_status(
        &self,
        ctx: &WriteCtx,
        status: StatusId,
        patch: StatusPatch,
    ) -> Result<Written<Status>, StoreError>;

    /// Reorders every status in a board.
    async fn reorder_statuses(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        kind: ItemKind,
        statuses: Vec<StatusId>,
    ) -> Result<Written<Vec<Status>>, StoreError>;

    /// Deletes a status, optionally moving its items to another status.
    async fn delete_status(
        &self,
        ctx: &WriteCtx,
        status: StatusId,
        move_to: Option<StatusId>,
    ) -> Result<Written<u64>, StoreError>;

    /// Reads an item and its detail from one consistent snapshot.
    async fn get_item(&self, item: ItemId) -> Result<Snapshot<ItemDetail>, StoreError>;

    /// Resolves and reads an item in one snapshot. Requires membership of
    /// its current board and, for a board-qualified reference, the named board.
    async fn get_item_for_member(
        &self,
        item: &ItemRef,
        member: AgentId,
    ) -> Result<Snapshot<ItemDetail>, StoreError> {
        let _ = (item, member);
        Err(StoreError::Unsupported("scoped item reads"))
    }

    /// Finds tasks across boards ordered by `(board_id, number)`.
    async fn find_items(
        &self,
        query: FindItemsQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError>;

    /// Finds item cards inside the member's board scope before paging.
    async fn find_items_for_member(
        &self,
        query: FindItemsQuery,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<ItemCard>, StoreError> {
        let _ = (query, page, member);
        Err(hosted_read_unsupported())
    }

    /// Lists the task cards of one status category across boards, in the
    /// unified order: priority (urgent first, unknown last), then board slug
    /// (bytewise) and id, then status position and id, then rank and id.
    /// Keyset-paged: a token names the last card's sort key, so a page never
    /// repeats or skips a card that did not move. `page.limit` is at most
    /// [`board_core::limits::MAX_BOARD_PER_STATUS`].
    ///
    /// This is [`Store::query_items`] with one `status_category` condition
    /// and [`QueryOrder::Unified`]: the same engine, not a second path.
    async fn unified_column(
        &self,
        query: UnifiedColumnQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError> {
        query.validate(&page)?;
        self.query_items(FilterQuery::unified_column(&query), page)
            .await
    }

    /// Lists the cards of one kind that match a resolved filter, on the given
    /// boards (none: every board), in `query.order`.
    ///
    /// - Keyset-paged: a token holds the last card's full sort key and its id
    ///   as values. A page never repeats a card, and a card whose sort key
    ///   did not change between pages is never skipped or listed twice.
    /// - The page carries the cursor its snapshot is consistent with.
    /// - `page.limit` is 1 to [`board_core::limits::MAX_BOARD_PER_STATUS`].
    /// - [`QueryOrder::Rank`] needs exactly one board.
    /// - A token from another order is `Invalid`.
    /// - A page that runs longer than the backend's time budget
    ///   ([`board_core::limits::QUERY_PAGE_BUDGET_MS`]) stops and is
    ///   [`StoreError::QueryBudget`]. A page that waits for the backend's
    ///   capacity (a free read connection) until its deadline, and does not
    ///   start, is [`StoreError::QueryBusy`].
    async fn query_items(
        &self,
        query: FilterQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError>;

    /// Groups the cards a [`FilterQuery`] matches, from one snapshot.
    ///
    /// - Each group has its key, its total and its first page of
    ///   `page.limit` cards in `query.order`. With a sub-grouping, each group
    ///   has its sub-groups in the same shape, and no page of its own.
    /// - The groups follow the group order (see [`GroupQuery`]). At most
    ///   [`board_core::limits::MAX_QUERY_GROUPS`] groups and
    ///   [`board_core::limits::MAX_QUERY_SUB_GROUPS`] sub-groups are listed.
    ///   The others are left out and `truncated` is true.
    /// - A group's next page is [`Store::query_items`] with the group's
    ///   [`board_core::filter::Grouping::key_condition`] added to the filter.
    /// - `page.after` must be `None`.
    /// - The read has the time budget and the read-connection share of a
    ///   [`Store::query_items`] page. A read that uses all of its budget
    ///   stops and is [`StoreError::QueryBudget`].
    async fn query_groups(
        &self,
        query: GroupQuery,
        page: PageRequest,
    ) -> Result<board_core::filter::GroupedPage, StoreError>;

    /// Counts the cards for each value of `property`, under the filter
    /// without its conditions on that property
    /// ([`board_core::filter::other_filters`]), from one snapshot. Also counts
    /// the cards the full filter matches and those of the scope and kind it
    /// excludes. The values follow the group order, at most
    /// [`board_core::limits::MAX_QUERY_GROUPS`] of them. `query.order` is not
    /// used. The read has the time budget of a [`Store::query_items`] page,
    /// as [`Store::query_groups`] has.
    async fn facet_counts(
        &self,
        query: FilterQuery,
        property: board_core::filter::Grouping,
    ) -> Result<board_core::filter::FacetCounts, StoreError>;
    /// The day series of the `stats` read ([`StatsQuery`]), from one
    /// snapshot, with the time budget [`board_core::limits::STATS_BUDGET_MS`].
    /// At most one `stats` read runs at a time, and it never takes a
    /// [`Store::query_items`] permit: a second read waits for the first
    /// until its own budget ends, then fails as `QueryBusy`.
    ///
    /// - `created` and `completed` count the items whose current
    ///   `created_at` and `completed_at` are in the day; `scope` and `done`
    ///   count them by the end of the day.
    /// - `comments` counts `comment_added` events, and `status_changes`
    ///   counts `item_moved` events whose status changed, by the event's
    ///   own `at`. The read walks the events from the first one at or after
    ///   `start` minus [`board_core::limits::STATS_SLACK_MS`] to the first
    ///   one at or after the end plus that slack. When that is more than
    ///   `max_events` events, it walks the first `max_events` of them and
    ///   says so in `truncated`.
    /// - Every count uses the item's current board, project, owner and kind.
    /// - The store resolves `boards`, `projects` and `owners` inside the read,
    ///   under its permit and its deadline. An unknown reference is
    ///   `NotFound`, and a project reference that names a task is `Invalid`.
    ///   The caller limits how many references it sends.
    ///
    /// `days` is 1 to [`board_core::limits::STATS_MAX_DAYS`] and
    /// `tz_offset_min` is -840 to 840; another value is `Invalid`.
    async fn stats(&self, query: StatsQuery) -> Result<board_core::Stats, StoreError>;
    /// Reads the catalog of `scope`, gives it to `resolve`, then runs the
    /// [`FilterQuery`] that `resolve` returns, as [`Store::query_items`]
    /// does. One read transaction holds all three steps:
    ///
    /// - The catalog is the one that [`Store::filter_catalog`] gives for
    ///   `scope`.
    /// - `scope.member` restricts both the catalog and all rows and counts.
    ///   It is independent of the resolver's filter and explicit board list.
    ///   Named items in `scope.item_names` are only resolved for this member.
    /// - The names in the filter resolve against the snapshot that the page
    ///   reads. So the page is consistent with its `cursor`: a board, status
    ///   or label change after the catalog read is also after the cursor.
    /// - One time budget holds the catalog read, the resolution and the page.
    ///   It includes the wait for a connection.
    ///
    /// `resolve` runs once, inside the read. It must not block on the store.
    /// Its error comes back as it is.
    async fn query_items_in_scope(
        &self,
        scope: CatalogQuery,
        resolve: ScopeResolver,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, ScopedQueryError>;

    /// Reads the catalog of `scope`, gives it to `resolve`, then runs the
    /// [`GroupQuery`] that `resolve` returns, as [`Store::query_groups`]
    /// does. One read transaction and one time budget hold the three steps,
    /// with the same rules as [`Store::query_items_in_scope`]. So the
    /// totals, the first pages and the `cursor` are consistent with the
    /// catalog that the names resolve against.
    async fn query_groups_in_scope(
        &self,
        scope: CatalogQuery,
        resolve: GroupResolver,
        page: PageRequest,
    ) -> Result<board_core::filter::GroupedPage, ScopedQueryError>;

    /// Reads the catalog of `scope`, gives it to `resolve`, then counts the
    /// [`FacetQuery`] that `resolve` returns, as [`Store::facet_counts`]
    /// does. One read transaction and one time budget hold the three steps,
    /// with the same rules as [`Store::query_items_in_scope`].
    async fn facet_counts_in_scope(
        &self,
        scope: CatalogQuery,
        resolve: FacetResolver,
    ) -> Result<board_core::filter::FacetCounts, ScopedQueryError>;

    /// Reads the catalog that a filter resolves against, in
    /// one read transaction:
    ///
    /// - The boards of the scope, with their ids and current slugs. Explicit
    ///   references keep the request order. A board that the request names
    ///   two times (or by slug and id) is one board, at its first place.
    ///   Without references, every board, in slug order.
    /// - Only when `query.statuses` is set: the statuses of those boards
    ///   (for each board, the task statuses, then the project statuses, in
    ///   position order).
    /// - Only when `query.labels` is set: the labels of those boards (for
    ///   each board, in name order).
    ///
    /// An unknown board reference is `NotFound`. More than
    /// [`board_core::limits::MAX_UNIFIED_BOARDS`] references is `Invalid`.
    async fn filter_catalog(&self, query: CatalogQuery) -> Result<ScopeCatalog, StoreError>;

    /// Lists current occurrences addressed to one agent, newest first.
    async fn mentions_of(
        &self,
        agent: AgentId,
        page: PageRequest,
    ) -> Result<Page<MentionListItem>, StoreError>;
    /// Lists occurrences on the member's boards before paging.
    async fn mentions_of_for_member(
        &self,
        agent: AgentId,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<MentionListItem>, StoreError> {
        let _ = (agent, page, member);
        Err(hosted_read_unsupported())
    }

    /// Lists item cards in the query's documented order.
    async fn list_items(
        &self,
        query: ItemQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError>;
    /// Lists cards and checks board membership in the same snapshot.
    async fn list_items_for_member(
        &self,
        query: ItemQuery,
        references: ItemListRefs,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<ItemCard>, StoreError> {
        let _ = (query, references, page, member);
        Err(hosted_read_unsupported())
    }

    /// Returns a bounded first page for each status column.
    /// Pass `viewer` to populate `BoardView::viewer_role` in the same read.
    async fn get_board_view(
        &self,
        board: BoardId,
        kind: ItemKind,
        per_status: u32,
        viewer: Option<AgentId>,
    ) -> Result<BoardView, StoreError>;
    /// Reads a board view and checks board membership in the same snapshot.
    async fn get_board_view_for_member(
        &self,
        board: BoardId,
        kind: ItemKind,
        per_status: u32,
        member: AgentId,
    ) -> Result<BoardView, StoreError> {
        let _ = (board, kind, per_status, member);
        Err(hosted_read_unsupported())
    }

    /// Creates an item, using its key fingerprint to check keyed-create retries.
    async fn create_item(
        &self,
        ctx: &WriteCtx,
        item: NewItem,
        key_fingerprint: Option<Fingerprint>,
    ) -> Result<Written<ItemCreated>, StoreError>;

    /// Replays an existing permanent item key atomically with credential,
    /// membership and fingerprint checks. Missing keys return `NotFound`.
    async fn replay_item_key(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        key: board_core::ItemKey,
        fingerprint: Fingerprint,
    ) -> Result<Written<ItemCreated>, StoreError>;

    /// Updates an item's editable fields if its precondition still holds.
    async fn update_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        patch: ItemPatch,
        precondition: Precondition,
    ) -> Result<Written<ItemUpdated>, StoreError>;

    /// Moves an item within or between status columns.
    async fn move_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        to: MoveTo,
        message: Option<StatusMessage>,
        precondition: Precondition,
    ) -> Result<Written<ItemTransition>, StoreError>;

    /// Moves a task to another board, preserving its item identity and keyed relations.
    ///
    /// The target attachment quota is supplied by the daemon because it is a
    /// runtime limit, not persisted board state.
    #[expect(
        clippy::too_many_arguments,
        reason = "the store API mirrors the move-item-board request contract"
    )]
    async fn move_item_board(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        to_board: BoardId,
        status: Option<StatusRef>,
        project: Option<ProjectId>,
        message: Option<StatusMessage>,
        precondition: Precondition,
        attachment_quota_bytes: u64,
    ) -> Result<Written<ItemBoardMoved>, StoreError>;

    /// Claims a specific item.
    async fn claim_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        claim: ClaimItem,
        precondition: Precondition,
    ) -> Result<Written<ItemTransition>, StoreError>;

    /// Atomically claims the next item matching the request.
    async fn claim_next_task(
        &self,
        ctx: &WriteCtx,
        claim: ClaimNext,
    ) -> Result<Written<Option<ItemTransition>>, StoreError>;

    /// Releases a claim and optionally moves the item.
    async fn release_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        release: ReleaseItem,
        precondition: Precondition,
    ) -> Result<Written<ItemTransition>, StoreError>;

    /// Records activity by the item's current owner without changing its version.
    async fn heartbeat_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
    ) -> Result<Written<ItemCard>, StoreError>;

    /// Deletes a item and, when requested, its descendants.
    async fn delete_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        cascade: bool,
        detach: bool,
        precondition: Precondition,
    ) -> Result<Written<u64>, StoreError>;

    /// Reads a item's events in sequence order.
    async fn item_history(
        &self,
        item: ItemId,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError>;

    /// Reads an item's events in ascending sequence order, starting at the
    /// supplied event cursor or timestamp when present.
    async fn item_history_since(
        &self,
        item: ItemId,
        since: Option<ActivitySince>,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError>;

    /// Reads an item's events in descending sequence order (the same events
    /// as [`Store::item_history_since`], newest first). `since` is still the
    /// lower bound, so the pages walk down to it. The `next` token pages to
    /// older events. A token that [`Store::item_history_since`] made (or the
    /// reverse) is `Invalid`, and so is a token that another read, item or
    /// `since` made.
    async fn item_history_newest_first(
        &self,
        item: ItemId,
        since: Option<ActivitySince>,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError>;

    /// Reads a current member's item history, filtering before pagination.
    async fn item_history_for_member(
        &self,
        item: ItemId,
        since: Option<ActivitySince>,
        page: PageRequest,
        newest_first: bool,
        member: AgentId,
    ) -> Result<Page<Event>, StoreError> {
        let _ = (item, since, page, newest_first, member);
        Err(hosted_read_unsupported())
    }

    /// Reads item-scoped events newest first for one validated activity scope.
    async fn activity(
        &self,
        query: ActivityQuery,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError>;

    /// Reads activity for a member, filtering before pagination.
    async fn activity_for_member(
        &self,
        query: ActivityQuery,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Event>, StoreError> {
        let _ = (query, page, member);
        Err(hosted_read_unsupported())
    }

    /// Reads hosted member activity with grant-first event filtering.
    /// Resolves source, filter boards, and filter projects inside
    /// the page transaction. An unknown source or an ungranted board
    /// takes the same code path as an empty result.
    async fn activity_hosted(
        &self,
        _request: HostedActivityRequest,
        _page: PageRequest,
    ) -> Result<Page<Event>, StoreError> {
        Err(hosted_read_unsupported())
    }

    /// Reads one retained description revision and its predecessor's text.
    async fn get_description_revision(
        &self,
        item: ItemId,
        revision: u64,
    ) -> Result<Snapshot<DescriptionRevision>, StoreError>;
    /// Resolves the item and reads the description revision for a board member.
    async fn get_description_revision_for_member(
        &self,
        item: &ItemRef,
        revision: u64,
        member: AgentId,
    ) -> Result<Snapshot<DescriptionRevision>, StoreError> {
        let _ = (item, revision, member);
        Err(hosted_read_unsupported())
    }

    /// Removes older description revisions while retaining the current text.
    /// The item owner or a board member may purge; the purge event is committed
    /// in the same transaction as the deletion.
    async fn purge_description_revisions(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
    ) -> Result<Written<()>, StoreError>;

    /// Adds a comment or progress note with the default mention behavior.
    async fn add_comment(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        body: CommentBody,
        kind: CommentKind,
        reply_to: Option<CommentId>,
        pre: Precondition,
    ) -> Result<Written<CommentAdded>, StoreError> {
        self.add_comment_with_options(
            ctx,
            item,
            body,
            CommentOptions {
                kind,
                reply_to,
                precondition: pre,
                ..CommentOptions::default()
            },
        )
        .await
    }

    /// Adds a comment or progress note. If requested, checks membership for
    /// mention side effects in the same transaction as the comment write.
    async fn add_comment_with_options(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        body: CommentBody,
        options: CommentOptions,
    ) -> Result<Written<CommentAdded>, StoreError>;

    /// Gets one comment by id. A deleted comment returns its tombstone.
    async fn get_comment(&self, comment: CommentId) -> Result<Comment, StoreError>;

    /// Reads a comment and checks membership of its item's board in one snapshot.
    async fn get_comment_for_member(
        &self,
        comment: CommentId,
        member: AgentId,
    ) -> Result<Comment, StoreError> {
        let _ = (comment, member);
        Err(hosted_read_unsupported())
    }

    /// Reads the current body by exact id without loading attachments or reactions.
    /// A deleted or redacted comment has no body for delivery.
    async fn get_live_comment_body(
        &self,
        comment: CommentId,
    ) -> Result<Option<CommentBody>, StoreError>;

    /// Lists an item's comments in creation order.
    async fn list_comments(
        &self,
        item: ItemId,
        page: PageRequest,
    ) -> Result<Page<Comment>, StoreError>;

    /// Lists an item's comments in descending creation order (the same
    /// comments as [`Store::list_comments`], newest first, with the same
    /// content). The `next` token pages to older comments. A token that
    /// [`Store::list_comments`] made (or the reverse) is `Invalid`, and so is
    /// a token that another read or item made.
    async fn list_comments_newest_first(
        &self,
        item: ItemId,
        page: PageRequest,
    ) -> Result<Page<Comment>, StoreError>;

    /// Resolves an item and lists comments in the same snapshot. Requires
    /// membership of the current board and any board named in the reference.
    async fn list_comments_for_member(
        &self,
        item: &ItemRef,
        page: PageRequest,
        newest_first: bool,
        member: AgentId,
    ) -> Result<Page<Comment>, StoreError> {
        let _ = (item, page, newest_first, member);
        Err(StoreError::Unsupported("scoped comment reads"))
    }

    /// Lists the replies to one root comment in creation order.
    async fn list_thread(
        &self,
        root: CommentId,
        page: PageRequest,
    ) -> Result<Page<Comment>, StoreError> {
        let _ = (root, page);
        Err(StoreError::Unsupported("comment threads"))
    }

    /// Lists replies and checks membership of the root's item board in one snapshot.
    async fn list_thread_for_member(
        &self,
        root: CommentId,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Comment>, StoreError> {
        let _ = (root, page, member);
        Err(StoreError::Unsupported("scoped thread reads"))
    }

    /// Resolves one root thread, optionally with a reply as its answer.
    async fn resolve_thread(
        &self,
        ctx: &WriteCtx,
        root: CommentId,
        answer: Option<CommentId>,
    ) -> Result<Written<ThreadChanged>, StoreError> {
        let _ = (ctx, root, answer);
        Err(StoreError::Unsupported("comment threads"))
    }

    /// Reopens one resolved root thread.
    async fn reopen_thread(
        &self,
        ctx: &WriteCtx,
        root: CommentId,
    ) -> Result<Written<ThreadChanged>, StoreError> {
        let _ = (ctx, root);
        Err(StoreError::Unsupported("comment threads"))
    }

    /// Replaces a comment's text: author only. Saves the replaced
    /// text as a revision, re-indexes mentions and writes `comment_edited`
    /// in the same transaction. `if_revision` applies the edit only at that
    /// revision.
    async fn edit_comment(
        &self,
        ctx: &WriteCtx,
        comment: CommentId,
        body: CommentBody,
        if_revision: Option<u64>,
    ) -> Result<Written<CommentEdited>, StoreError> {
        let _ = (ctx, comment, body, if_revision);
        Err(StoreError::Unsupported("comment edits"))
    }

    /// Lists a comment's saved earlier texts, oldest first (at most
    /// [`board_core::limits::MAX_COMMENT_REVISIONS`]).
    async fn list_comment_revisions(
        &self,
        comment: CommentId,
    ) -> Result<Snapshot<Vec<CommentRevision>>, StoreError> {
        let _ = comment;
        Err(StoreError::Unsupported("comment edits"))
    }

    /// Reads comment revisions and checks the comment's current board grant.
    async fn list_comment_revisions_for_member(
        &self,
        comment: CommentId,
        member: AgentId,
    ) -> Result<Snapshot<Vec<CommentRevision>>, StoreError> {
        let _ = (comment, member);
        Err(hosted_read_unsupported())
    }

    /// Deletes a comment: its author, a board admin or the local
    /// administrator. In one transaction it keeps a tombstone row, removes
    /// the text from the row, its revisions, mentions, reactions, stored
    /// event payloads, keyed results and inbox notices, removes the
    /// comment's attachments, and writes `comment_deleted` and
    /// `item_counters`. A delete of a tombstone changes nothing.
    async fn delete_comment(
        &self,
        ctx: &WriteCtx,
        comment: CommentId,
    ) -> Result<Written<CommentDeleted>, StoreError> {
        let _ = (ctx, comment);
        Err(StoreError::Unsupported("comment deletes"))
    }

    /// Removes a comment's saved earlier texts without deleting it, with the
    /// access rules of [`Store::delete_comment`]. Returns the number removed;
    /// writes `comment_revisions_purged` only when it removed one.
    async fn purge_comment_revisions(
        &self,
        ctx: &WriteCtx,
        comment: CommentId,
    ) -> Result<Written<u64>, StoreError> {
        let _ = (ctx, comment);
        Err(StoreError::Unsupported("comment deletes"))
    }

    /// Adds the actor's reaction to a comment or a description.
    /// A repeat changes nothing and writes no event. Returns the target's
    /// reactions.
    async fn react(
        &self,
        ctx: &WriteCtx,
        target: ReactionTarget,
        name: ReactionName,
    ) -> Result<Written<Vec<ReactionSummary>>, StoreError> {
        let _ = (ctx, target, name);
        Err(StoreError::Unsupported("reactions"))
    }

    /// Removes the actor's reaction. Removing an absent reaction changes
    /// nothing and writes no event. Returns the target's reactions.
    async fn unreact(
        &self,
        ctx: &WriteCtx,
        target: ReactionTarget,
        name: ReactionName,
    ) -> Result<Written<Vec<ReactionSummary>>, StoreError> {
        let _ = (ctx, target, name);
        Err(StoreError::Unsupported("reactions"))
    }

    /// Lists the reactions on a comment or a description, in name order.
    async fn list_reactions(
        &self,
        target: ReactionTarget,
    ) -> Result<Snapshot<Vec<ReactionSummary>>, StoreError> {
        let _ = target;
        Err(StoreError::Unsupported("reactions"))
    }

    /// Resolves the item and reads its reactions for a board member.
    async fn list_reactions_for_member(
        &self,
        item: &ItemRef,
        comment: Option<CommentId>,
        member: AgentId,
    ) -> Result<Snapshot<Vec<ReactionSummary>>, StoreError> {
        let _ = (item, comment, member);
        Err(hosted_read_unsupported())
    }

    /// Lists the keys with pending erasure records without a durable sync.
    async fn pending_blob_erasures(&self) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }

    /// Reads the erasure records and their reference checks in one snapshot.
    /// Makes the records and checks durable before it returns the keys.
    /// If it fails, the caller does not unlink any file.
    async fn checked_blob_erasures(&self) -> Result<Vec<(String, bool)>, StoreError> {
        Err(StoreError::Unsupported("file erasure"))
    }

    /// As [`Store::checked_blob_erasures`], with the generation of each
    /// record when the store counts them. The daemon returns that
    /// generation in [`BlobErasure::ErasedAt`]. The default gives
    /// `None` for each record.
    async fn checked_blob_erasures_with_generation(
        &self,
    ) -> Result<Vec<(String, bool, Option<i64>)>, StoreError> {
        Ok(self
            .checked_blob_erasures()
            .await?
            .into_iter()
            .map(|(key, in_use)| (key, in_use, None))
            .collect())
    }

    /// The pending erasure keys that a delete of `comment` recorded:
    /// the delete (or a keyed retry of it) answers a failure only
    /// while one of these stays pending, never for another comment's file.
    async fn comment_blob_erasures(&self, comment: CommentId) -> Result<Vec<String>, StoreError> {
        let _ = comment;
        Ok(Vec::new())
    }

    /// Lists the pending erasure keys that a delete owns.
    /// An item or board delete also owns pending records for the attachments
    /// and comments that it removes. It does not own records from other
    /// items or boards.
    async fn delete_blob_erasures(&self, source: ErasureSource) -> Result<Vec<String>, StoreError> {
        match source {
            ErasureSource::Comment(comment) => self.comment_blob_erasures(comment).await,
            ErasureSource::Item(_) | ErasureSource::Board(_) | ErasureSource::Attachment(_) => {
                Ok(Vec::new())
            }
        }
    }

    /// The item or board that a delete removed, read from the delete's own
    /// event. `cursor` is the cursor of the delete's
    /// stored result. It is the last `item_deleted` event (for
    /// [`DeletedKind::Item`]) or `board_deleted` event at or before
    /// `cursor`: the events of one write are contiguous, and an item
    /// delete writes the event of the item that it names after those of
    /// its descendants. A keyed replay of a delete that named the item or
    /// board by number, key or slug, which no longer resolve, finds the
    /// delete's erasure records with it. `None` when the log no longer
    /// holds the cursor's event.
    async fn deleted_at(
        &self,
        cursor: &Cursor,
        kind: DeletedKind,
    ) -> Result<Option<ErasureSource>, StoreError> {
        let _ = (cursor, kind);
        Ok(None)
    }

    /// Removes erasure records after the daemon handled them.
    /// Bookkeeping: it writes no event. An [`BlobErasure::Erased`] record
    /// goes: the file is gone, and no upload published it again (the daemon
    /// erases under the exclusive blob lock). An [`BlobErasure::ErasedAt`]
    /// record goes only when its generation is the one that the store
    /// holds for the key, and a newer generation keeps the record.
    /// An [`BlobErasure::InUse`]
    /// record goes only while an attachment still uses the key, in the same
    /// transaction: when a comment delete removed that last use after the
    /// daemon's check, the record is that delete's obligation and stays.
    async fn finish_blob_erasures(&self, done: Vec<BlobErasure>) -> Result<(), StoreError> {
        let _ = done;
        Ok(())
    }

    /// Records a blob key for erasure: the daemon published a file
    /// whose attachment commit then failed, so nothing may use it. The
    /// daemon erases it under the exclusive blob lock, after it checks the
    /// references again. Bookkeeping: it writes no event.
    async fn record_blob_erasure(&self, key: String) -> Result<(), StoreError> {
        let _ = key;
        Ok(())
    }

    /// Atomically records an uploaded blob and updates its item counters/events.
    /// A new write requires `blob.key` to equal `sha256/` followed by the
    /// lowercase hexadecimal `blob.sha256`, or returns [`StoreError::Invalid`].
    /// Idempotency replays return the stored result without validating the key.
    async fn add_attachment(
        &self,
        ctx: &WriteCtx,
        new: NewAttachment,
    ) -> Result<Written<Attachment>, StoreError>;

    /// Removes an attachment when the caller is its uploader or item owner.
    async fn delete_attachment(
        &self,
        ctx: &WriteCtx,
        attachment: AttachmentId,
        if_owner: Option<Option<AgentId>>,
    ) -> Result<Written<Attachment>, StoreError>;

    /// Checks if the item is gone, or the given comment is gone or deleted.
    async fn attachment_parent_deleted(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
    ) -> Result<bool, StoreError>;

    /// Lists item and comment attachments, or one comment's attachments, by id.
    async fn list_attachments(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
        page: PageRequest,
    ) -> Result<Page<Attachment>, StoreError>;

    /// Lists attachments and checks membership of the item's board in one snapshot.
    async fn list_attachments_for_member(
        &self,
        item: &ItemRef,
        comment: Option<CommentId>,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Attachment>, StoreError> {
        let _ = (item, comment, page, member);
        Err(StoreError::Unsupported("scoped attachment lists"))
    }

    /// Reads attachment metadata from one consistent snapshot.
    async fn get_attachment(
        &self,
        attachment: AttachmentId,
    ) -> Result<Snapshot<Attachment>, StoreError>;

    /// Reads attachment metadata and its private blob key for download.
    async fn attachment_blob(
        &self,
        attachment: AttachmentId,
    ) -> Result<Snapshot<(Attachment, String)>, StoreError>;
    /// Reads attachment metadata and checks board membership in the same snapshot.
    async fn get_attachment_for_member(
        &self,
        attachment: board_core::AttachmentId,
        member: AgentId,
    ) -> Result<Snapshot<Attachment>, StoreError> {
        let snapshot = self.attachment_blob_for_member(attachment, member).await?;
        Ok(Snapshot {
            value: snapshot.value.0,
            cursor: snapshot.cursor,
        })
    }
    /// Reads an attachment and its blob key with the membership check in the same snapshot.
    async fn attachment_blob_for_member(
        &self,
        attachment: board_core::AttachmentId,
        member: AgentId,
    ) -> Result<Snapshot<(Attachment, String)>, StoreError> {
        let _ = (attachment, member);
        Err(hosted_read_unsupported())
    }

    /// Returns the supplied keys that remain referenced by attachment rows.
    async fn attachment_keys_referenced(
        &self,
        keys: &[String],
    ) -> Result<BTreeSet<String>, StoreError>;

    /// Returns the supplied keys with erasure records. Does not sync the WAL.
    async fn recorded_blob_erasures(&self, keys: &[String])
    -> Result<BTreeSet<String>, StoreError>;

    /// Reads everything upload admission checks before any byte is read, in
    /// one snapshot: the item's card, whether `agent` is a member of its
    /// board, whether `comment` (when given) is on the item, the board's
    /// attachment bytes in use and the total across every board.
    /// `add_attachment` rechecks the quotas in its write transaction; this
    /// read only lets the daemon refuse early.
    async fn attachment_admission(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
        agent: AgentId,
    ) -> Result<AttachmentAdmission, StoreError>;

    /// Returns attachment bytes counted across all boards.
    async fn attachment_bytes_total(&self) -> Result<u64, StoreError>;

    /// Creates revision 1 in the board's paired vault; refuses an existing exact path.
    /// The authorization, size and keyed replay rules of [`Store::update_wiki_page`]
    /// apply. A create has no prior revision and appends one metadata-only
    /// creation event in the insert transaction.
    async fn create_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        path: WikiPath,
        markdown: String,
        limits: WikiLimits,
    ) -> Result<Written<WikiPageHead>, StoreError> {
        let _ = (ctx, board, path, markdown, limits);
        Err(wiki::unsupported())
    }

    /// Replaces Markdown at the required revision, retaining the page's id and path.
    /// Revalidate the credential and board write access in the transaction,
    /// before resolving or disclosing a current revision or a cached result.
    /// Check expiry against trusted time sampled after acquiring the writer.
    /// Agent writes require membership; local administration uses explicit authority.
    /// A page id addressed through another board is not found.
    ///
    /// An authorized keyed replay returns the original value and cursor, even when
    /// the original expected revision is now stale. It writes and publishes nothing.
    /// Bind the fingerprint to the actual operation, board, target, expected
    /// revision and exact Markdown in the existing caller/key namespace.
    /// Reject a mismatch, even if the caller supplies the original fingerprint.
    /// Only a fresh write checks `expected_revision`; a mismatch returns
    /// `Conflict(WikiRevisionMismatch)` without changing anything.
    ///
    /// Check the page's Markdown byte cap and projected vault total (current and
    /// retained Markdown after pruning the edited page's oldest prior revisions).
    /// Refuse an over-limit edit without changing existing content. For an accepted
    /// edit, save the previous revision, advance the current revision, prune,
    /// update indexes, append one `wiki_page_updated` event, and save any keyed
    /// result and its cursor in one transaction. The event identifies the board,
    /// page and new revision without carrying Markdown. A failure at any step
    /// leaves none of those effects committed.
    async fn update_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        page: WikiPageId,
        expected_revision: u64,
        markdown: String,
        limits: WikiLimits,
    ) -> Result<Written<WikiPageHead>, StoreError> {
        let _ = (ctx, board, page, expected_revision, markdown, limits);
        Err(wiki::unsupported())
    }

    /// Appends exact UTF-8 bytes, with no separator, at the required revision.
    /// The update authorization, retention, size and event rules apply to the
    /// resulting page. Check the revision and join the text inside the write
    /// transaction. A retry is bound to the append operation and its suffix,
    /// not the resulting page text.
    async fn append_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        page: board_core::id::WikiPageId,
        expected_revision: u64,
        suffix: String,
        limits: WikiLimits,
    ) -> Result<Written<WikiPageHead>, StoreError> {
        let _ = (ctx, board, page, expected_revision, suffix, limits);
        Err(wiki::unsupported())
    }

    /// Reads current Markdown by exact path in one board vault. Check the
    /// credential and current board read access in the same snapshot before
    /// returning the page. Local task reads do not require membership. When
    /// administrator grants are required, check membership in that same
    /// snapshot and return not found for a hidden board. Check expiry against
    /// trusted time sampled after acquiring the reader, no earlier than `now`.
    async fn read_wiki_page(
        &self,
        actor: &ActorRef,
        board: BoardId,
        path: &WikiPath,
        now: Timestamp,
    ) -> Result<Snapshot<WikiPage>, StoreError> {
        let _ = (actor, board, path, now);
        Err(wiki::unsupported())
    }

    /// Lists page metadata in exact path order with the same access check as
    /// [`Store::read_wiki_page`]. The page token is scoped to the board.
    async fn list_wiki_pages(
        &self,
        actor: &ActorRef,
        board: BoardId,
        page: PageRequest,
        now: Timestamp,
    ) -> Result<Page<WikiPageHead>, StoreError> {
        let _ = (actor, board, page, now);
        Err(wiki::unsupported())
    }

    /// Reads the retained prior revisions, newest first, excluding current text.
    /// Check the credential and board access in the same snapshot before
    /// returning text or counts. The page id must belong to the selected board.
    async fn list_wiki_revisions(
        &self,
        actor: &ActorRef,
        board: BoardId,
        page: WikiPageId,
        now: Timestamp,
    ) -> Result<Snapshot<Vec<WikiRevision>>, StoreError> {
        let _ = (actor, board, page, now);
        Err(wiki::unsupported())
    }

    /// Writes a consistent database snapshot to a path that must not exist,
    /// returning the distinct blobs referenced by that snapshot.
    async fn backup(&self, dest: &Path) -> Result<Vec<BlobDigest>, StoreError>;

    /// Reads events after a valid cursor, with optional board/item filters.
    async fn events_after(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>, StoreError>;

    /// [`Store::events_after`] with the time budget and the read-connection
    /// share of a [`Store::query_items`] page, for reads that a remote
    /// client starts on its own timer (MCP Events polls, ADR 0002). It
    /// returns the same events. A read that uses all of its budget stops
    /// and is [`StoreError::QueryBudget`]; a read that waits for capacity
    /// until its deadline, and does not start, is [`StoreError::QueryBusy`].
    async fn events_after_budgeted(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>, StoreError>;

    /// Reads a budgeted event page and its continuation.
    async fn events_after_page(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<EventScan, StoreError> {
        Ok(EventScan {
            events: self.events_after_budgeted(cursor, filter, limit).await?,
            continuation: None,
            durable_after: *cursor,
        })
    }
    /// Binds a continuation to the last durable cursor in the response.
    fn event_delivery_cursor(
        &self,
        continuation: Cursor,
        _filter: &EventFilter,
        _delivered: Cursor,
    ) -> Result<Cursor, StoreError> {
        Ok(continuation)
    }
}

/// One selector for cross-board pull-request search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindItemsSelector {
    /// Match one exact pull request.
    PullRequest(PullRequestRef),
    /// Match any pull request in this repository.
    Repo(RepoRef),
}

/// One status category's column across boards (`unified_column`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedColumnQuery {
    /// The category whose statuses' tasks are listed.
    pub category: board_core::StatusCategory,
    /// Only these boards; empty means every board.
    pub boards: Vec<BoardId>,
}

impl UnifiedColumnQuery {
    /// Rejects the unknown category, too many boards and an out-of-range page
    /// size before querying a backend.
    pub fn validate(&self, page: &PageRequest) -> Result<(), StoreError> {
        if self.category == board_core::StatusCategory::Unknown {
            return Err(StoreError::Invalid(
                "category must be a known category".into(),
            ));
        }
        if self.boards.len() > board_core::limits::MAX_UNIFIED_BOARDS {
            return Err(StoreError::Invalid(format!(
                "boards: at most {}",
                board_core::limits::MAX_UNIFIED_BOARDS
            )));
        }
        if page.limit == 0 || page.limit > board_core::limits::MAX_BOARD_PER_STATUS {
            return Err(StoreError::Invalid(format!(
                "limit must be between 1 and {}",
                board_core::limits::MAX_BOARD_PER_STATUS
            )));
        }
        Ok(())
    }
}

/// A `query_items` request: a scope, a kind, a
/// filter with every name already resolved to ids, and an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterQuery {
    /// Only these boards. An empty list means every board. The caller
    /// resolves slugs. A `board:` condition narrows this scope and never widens it.
    pub boards: Vec<BoardId>,
    /// Only items of this kind.
    pub kind: ItemKind,
    /// Every term must hold. `@me`, names and relative times are resolved.
    pub filter: ResolvedFilter,
    /// The order of the cards.
    pub order: QueryOrder,
    /// The time `stale` counts back from (the backend never reads the clock).
    pub now: Timestamp,
}

impl FilterQuery {
    /// The query behind `unified_column`: one category's tasks, unified order.
    pub fn unified_column(query: &UnifiedColumnQuery) -> Self {
        use board_core::filter::{
            FilterField, FilterOp, PredicateClass, ResolvedCondition, ResolvedTerm, ResolvedValues,
        };
        Self {
            boards: query.boards.clone(),
            kind: ItemKind::Task,
            filter: ResolvedFilter {
                all: vec![ResolvedTerm::Condition(ResolvedCondition {
                    field: FilterField::StatusCategory,
                    key: None,
                    op: FilterOp::Is,
                    values: ResolvedValues::Categories(vec![query.category]),
                    class: PredicateClass::Card,
                })],
            },
            order: QueryOrder::Unified,
            now: Timestamp(0),
        }
    }

    /// Rejects an unknown kind, too many boards, an out-of-range page size and
    /// `rank` across boards before querying a backend.
    pub fn validate(&self, page: &PageRequest) -> Result<(), StoreError> {
        if self.kind == ItemKind::Unknown {
            return Err(StoreError::Invalid("kind must be task or project".into()));
        }
        if self.boards.len() > board_core::limits::MAX_UNIFIED_BOARDS {
            return Err(StoreError::Invalid(format!(
                "boards: at most {}",
                board_core::limits::MAX_UNIFIED_BOARDS
            )));
        }
        if page.limit == 0 || page.limit > board_core::limits::MAX_BOARD_PER_STATUS {
            return Err(StoreError::Invalid(format!(
                "limit must be between 1 and {}",
                board_core::limits::MAX_BOARD_PER_STATUS
            )));
        }
        if self.order.needs_one_board() {
            let distinct: BTreeSet<BoardId> = self.boards.iter().copied().collect();
            if distinct.len() != 1 {
                return Err(StoreError::Invalid(
                    "rank order needs exactly one board: manual order exists only within one status column of one board".into(),
                ));
            }
        }
        // The waiting order reads only the waits of some agents.
        // A top-level term must limit the rows to waits
        // on agents: a `waiting:` condition that names agents, or an OR group
        // of only such conditions. So every card of the page has a wait.
        if self.order.needs_waiting_on() {
            use board_core::filter::{
                FilterField, FilterOp, ResolvedCondition, ResolvedTerm, ResolvedValues,
            };
            let names_agents = |condition: &ResolvedCondition| {
                matches!(
                    condition,
                    ResolvedCondition {
                        field: FilterField::WaitingOn,
                        op: FilterOp::Is | FilterOp::AnyOf,
                        values: ResolvedValues::Agents(ids),
                        ..
                    } if !ids.is_empty()
                )
            };
            let waits = self.filter.all.iter().any(|term| match term {
                ResolvedTerm::Condition(condition) => names_agents(condition),
                ResolvedTerm::Any { any } => !any.is_empty() && any.iter().all(names_agents),
            });
            if !waits {
                return Err(StoreError::Invalid(
                    "waiting order needs a waiting: condition with agents (for example waiting:@me): it orders the waits of those agents".into(),
                ));
            }
        }
        let conditions: usize = self
            .filter
            .all
            .iter()
            .map(|term| match term {
                board_core::filter::ResolvedTerm::Condition(_) => 1,
                board_core::filter::ResolvedTerm::Any { any } => any.len(),
            })
            .sum();
        // Two more than the language allows: a group's page adds the
        // conditions of its group and sub-group to a full filter.
        if conditions > board_core::limits::MAX_FILTER_CONDITIONS + 2 {
            return Err(StoreError::Invalid(format!(
                "a filter has at most {} conditions",
                board_core::limits::MAX_FILTER_CONDITIONS
            )));
        }
        Ok(())
    }
}

/// A grouped `query_items` request.
///
/// The group order:
///
/// - `status`: board slug and id, then the board's status order. Every status
///   of the scope that the filter's status, category and board conditions
///   allow is a group, also when it is empty.
/// - `status_category`: backlog, queued, active, review, blocked, done, then
///   unknown. Every category of those statuses is a group.
/// - `board`: board slug and id. Every board of those statuses is a group.
/// - `priority`: urgent, high, medium, low, then unknown, then none.
/// - `owner`: the agent handle without case, then the id.
/// - `label_group`: the member label's name without case, then its id. A
///   card with two member labels is in both groups.
/// - `project` and `parent`: the item's board slug and id, then its number.
/// - The `none` group comes last.
/// - Only `status`, `status_category` and `board` list empty groups. Under
///   a group on the status, a sub-grouping on the status lists only the
///   values that the group's statuses have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupQuery {
    /// The scope, kind, filter and order of every page.
    pub query: FilterQuery,
    /// The first level.
    pub group_by: board_core::filter::Grouping,
    /// The second level, optional.
    pub sub_group_by: Option<board_core::filter::Grouping>,
}

impl GroupQuery {
    /// Rejects what [`FilterQuery::validate`] rejects, a token, two equal
    /// levels, and the `rank` order with a grouping other than `status`.
    pub fn validate(&self, page: &PageRequest) -> Result<(), StoreError> {
        self.query.validate(page)?;
        if page.after.is_some() {
            return Err(StoreError::Invalid(
                "a grouped request lists first pages: page one group with its key instead".into(),
            ));
        }
        if self.sub_group_by.as_ref() == Some(&self.group_by) {
            return Err(StoreError::Invalid(
                "sub_group_by must differ from group_by".into(),
            ));
        }
        let only_status =
            self.group_by == board_core::filter::Grouping::Status && self.sub_group_by.is_none();
        if self.query.order.needs_one_board() && !only_status {
            return Err(StoreError::Invalid(
                "rank order needs a grouping by status only: manual order exists only within one status column".into(),
            ));
        }
        Ok(())
    }
}

/// The input of [`Store::stats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsQuery {
    /// Only items on these boards; `None` is every board.
    pub boards: Option<Vec<BoardRef>>,
    /// When not empty, only tasks in one of these projects.
    pub projects: Vec<ItemRef>,
    /// When not empty, only items that one of these agents owns.
    pub owners: Vec<AgentLookup>,
    /// Tasks or projects.
    pub kind: ItemKind,
    /// The first day, in the caller's offset.
    pub from: board_core::DueDate,
    /// The number of days, each 24 hours from the start of `from`.
    pub days: i64,
    /// The caller's offset from UTC, in minutes (east is positive):
    /// `from` starts at its UTC midnight minus this offset.
    pub tz_offset_min: i32,
    /// Most events the read walks
    /// ([`board_core::limits::STATS_MAX_EVENTS`] for the daemon).
    pub max_events: u64,
    /// A hosted member: limits boards to that agent's grants, returns
    /// `NotFound` for boards and projects on ungranted boards.
    pub member: Option<AgentId>,
}

/// The scope of a filter catalog read ([`Store::filter_catalog`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogQuery {
    /// These boards (ids or slugs), in this order. `None` means every board.
    pub boards: Option<Vec<BoardRef>>,
    /// Limits an all-board catalog to this agent's boards. An explicit list
    /// that names a board the agent has not joined returns `NotFound`, the
    /// same error as a missing board and with no board id.
    pub member: Option<AgentId>,
    /// Also read the statuses of the boards.
    pub statuses: bool,
    /// Also read the labels of the boards.
    pub labels: bool,
    /// Item references to resolve for `member`, in the same snapshot as the catalog.
    /// Unqualified references use the only board in scope, if there is one.
    pub item_names: std::collections::BTreeSet<String>,
}

impl CatalogQuery {
    /// Rejects too many board references before a backend reads them.
    pub fn validate(&self) -> Result<(), StoreError> {
        if self
            .boards
            .as_ref()
            .is_some_and(|boards| boards.len() > board_core::limits::MAX_UNIFIED_BOARDS)
        {
            return Err(StoreError::Invalid(format!(
                "boards: at most {}",
                board_core::limits::MAX_UNIFIED_BOARDS
            )));
        }
        Ok(())
    }
}

/// What [`Store::filter_catalog`] reads from one snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeCatalog {
    /// The boards of the scope.
    pub boards: Vec<board_core::filter::CatalogBoard>,
    /// Their statuses, when the query asks for them. Else empty.
    pub statuses: Vec<board_core::filter::CatalogStatus>,
    /// Their labels, when the query asks for them. Else empty.
    pub labels: Vec<board_core::filter::CatalogLabel>,
    /// Requested item references visible to the member, keyed by the original name.
    pub items: std::collections::BTreeMap<String, ItemId>,
}

/// Makes the [`FilterQuery`] of a page from the catalog of the page's own
/// snapshot ([`Store::query_items_in_scope`]).
pub type ScopeResolver =
    Box<dyn FnOnce(ScopeCatalog) -> Result<FilterQuery, ScopedQueryError> + Send>;

/// Makes the [`GroupQuery`] of a grouped read from the catalog of the
/// read's own snapshot ([`Store::query_groups_in_scope`]).
pub type GroupResolver =
    Box<dyn FnOnce(ScopeCatalog) -> Result<GroupQuery, ScopedQueryError> + Send>;

/// Makes the [`FacetQuery`] of a facet count from the catalog of the read's
/// own snapshot ([`Store::facet_counts_in_scope`]).
pub type FacetResolver =
    Box<dyn FnOnce(ScopeCatalog) -> Result<FacetQuery, ScopedQueryError> + Send>;

/// A `facet_counts` request: the counts of `property` under `query`
/// ([`Store::facet_counts`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FacetQuery {
    /// The scope, kind and filter. The order is not used.
    pub query: FilterQuery,
    /// The property to count.
    pub property: board_core::filter::Grouping,
}

/// The failure of a scoped read: [`Store::query_items_in_scope`],
/// [`Store::query_groups_in_scope`] or [`Store::facet_counts_in_scope`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScopedQueryError {
    /// The store failed, or it refused the request.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A name in the filter names nothing in the scope.
    #[error(transparent)]
    Resolve(#[from] board_core::filter::ResolveError),
    /// The page of one group names a key that the grouping does not have.
    #[error(transparent)]
    Group(#[from] board_core::filter::UnknownGroupKey),
}

/// Cross-board search plus optional owner-liveness filters and ordering.
/// Every given criterion must hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindItemsQuery {
    /// Optional pull request or repository selector.
    pub selector: Option<FindItemsSelector>,
    /// Only owned items whose activity is older than this timestamp.
    pub active_before: Option<Timestamp>,
    /// Only items whose owner agent is in this state.
    pub owner_state: Option<AgentState>,
    /// Field, link, owner, subscriber, waited-on agent, category, mention
    /// and title criteria.
    pub search: ItemSearch,
    /// Result ordering.
    pub sort: ItemSort,
    /// Only items of this kind (not a criterion on its own).
    pub kind: Option<ItemKind>,
    /// This board's matches first, then the other boards' (rank sort only):
    /// the picker order, the viewer's board before the rest.
    pub prefer_board: Option<BoardId>,
}

impl FindItemsQuery {
    /// A search by fields, link, owner, subscriber, waited-on agent or category alone, in
    /// board/number order.
    pub fn from_search(search: ItemSearch) -> Self {
        Self {
            selector: None,
            active_before: None,
            owner_state: None,
            search,
            sort: ItemSort::Rank,
            kind: None,
            prefer_board: None,
        }
    }

    /// Rejects unknown owner states and unbounded searches before querying a
    /// backend.
    pub fn validate(&self) -> Result<(), StoreError> {
        if self.owner_state == Some(AgentState::Unknown) {
            return Err(StoreError::Invalid(
                "owner_state must be active or disabled".into(),
            ));
        }
        if self.search.fields.len() > board_core::limits::MAX_FIELD_FILTERS {
            return Err(StoreError::Invalid(format!(
                "field: at most {} filters",
                board_core::limits::MAX_FIELD_FILTERS
            )));
        }
        if self.sort == ItemSort::Waiting && self.search.waiting_on.is_none() {
            return Err(StoreError::Invalid(
                "sort waiting requires waiting_on".into(),
            ));
        }
        if self.search.title.is_some() && self.sort != ItemSort::Rank {
            return Err(StoreError::Invalid(
                "title orders by board and number; it does not combine with sort activity".into(),
            ));
        }
        if self.prefer_board.is_some() && self.sort != ItemSort::Rank {
            return Err(StoreError::Invalid(
                "prefer_board orders by board and number; it does not combine with sort activity"
                    .into(),
            ));
        }
        if self.kind == Some(ItemKind::Unknown) {
            return Err(StoreError::Invalid("kind must be task or project".into()));
        }
        if self.selector.is_none()
            && self.active_before.is_none()
            && self.owner_state.is_none()
            && self.search.is_empty()
        {
            return Err(StoreError::Invalid(
                "find_items requires a pull request, repository, stale cutoff, owner state, field, link, owner, subscriber, waiting_on, category, mentioned agent or title"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Cross-board item criteria for `FindItemsQuery::search`; empty when unused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemSearch {
    /// Item must carry every one of these exact fields.
    pub fields: Vec<board_core::FieldFilter>,
    /// Item must carry this exact link.
    pub link: Option<board_core::LinkFilter>,
    /// Item owned by this agent.
    pub owner: Option<AgentId>,
    /// Item this agent subscribes to.
    pub subscriber: Option<AgentId>,
    /// Item waiting on this agent.
    pub waiting_on: Option<AgentId>,
    /// Item whose current status has this category.
    pub category: Option<board_core::StatusCategory>,
    /// Item with a current mention of this agent.
    pub mentioned: Option<AgentId>,
    /// Item whose title contains this text, ignoring case
    /// ([`board_core::TitleQuery::matches`]). A store reads a bounded number
    /// of items per request ([`board_core::limits::TITLE_SCAN_BUDGET`]); a page
    /// that reached the bound may be short and still carry a `next` token.
    pub title: Option<board_core::TitleQuery>,
}

impl ItemSearch {
    /// Whether no criterion is set.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
            && self.link.is_none()
            && self.owner.is_none()
            && self.subscriber.is_none()
            && self.waiting_on.is_none()
            && self.category.is_none()
            && self.mentioned.is_none()
            && self.title.is_none()
    }
}

/// A failure returned by the storage abstraction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ForbiddenReason {
    /// An administrator must make hosted membership changes.
    #[error("an administrator must change board membership")]
    MembershipGrantRequired,
    /// The caller is a board member but lacks administrator privileges.
    #[error("board {board} requires an admin")]
    AdminRequired {
        /// Board requiring an administrator.
        board: BoardId,
    },
    /// Only the uploader, the item's owner or a board admin may remove an
    /// attachment.
    #[error(
        "only the uploader, the item's owner or a board admin of {board} may remove this attachment"
    )]
    AttachmentRemoval {
        /// The attachment's board.
        board: BoardId,
    },
    /// Only the agent currently being waited on may submit structured answers.
    #[error("only the agent being waited on may answer this wait")]
    WaitTargetOnly,
    /// A third-party clear requires a wait ID and `force: true` (feature `wait.guard`).
    #[error("clearing the wait on {agent} ({wait_id}) requires force")]
    WaitClearRequiresForce {
        /// Wait id that requires a deliberate clear.
        wait_id: board_core::WaitId,
        /// Recipient of the wait.
        agent: Box<AgentRef>,
        /// Asker of the wait, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asker: Option<Box<AgentRef>>,
    },
    /// The actor is not permitted to move a task out of its source board.
    #[error("moving a task needs an admin of {source_slug}, its creator or its owner")]
    MoveBoardSource {
        /// Source board slug for actionable CLI output.
        #[serde(rename = "source")]
        source_slug: String,
    },
    /// Only a comment's author may edit it. A board admin and the
    /// local administrator are refused too.
    #[error("only the comment's author may edit it")]
    AuthorRequired,
    /// A structured wait answer cannot be edited: its answers are applied.
    #[error("a structured wait answer cannot be edited")]
    StructuredAnswer,
    /// Only the comment's author, a board admin or the local administrator
    /// may delete a comment or purge its revisions.
    #[error(
        "only the comment's author, a board admin of {board} or the local administrator may delete this comment"
    )]
    CommentDeleteRequired {
        /// The comment's board.
        board: BoardId,
    },
    /// Only the agents in the `delivery.urgent_senders` setting may mark a
    /// direct message urgent, also through the local administrator on their
    /// behalf.
    #[error("only the agents in delivery.urgent_senders may send an urgent message")]
    UrgentSenderRequired,
    /// The proposed owner of an item is not a member of the board.
    #[error("the proposed owner is not a board member; ask a board administrator to add them")]
    ProposedOwnerNotMember {
        /// Board the proposed owner must join.
        board: BoardId,
    },
    /// A forbidden reason this build does not know.
    #[serde(other)]
    #[error("forbidden")]
    Unknown,
}

/// A failure returned by the storage abstraction.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// The agent is absent, disabled, or no longer holds this credential.
    #[error("agent credential is no longer valid")]
    Unauthorized,
    /// The requested entity does not exist.
    #[error("{what} not found")]
    NotFound {
        /// The kind of entity that was not found.
        what: &'static str,
    },
    /// The request conflicts with the current domain state.
    #[error(transparent)]
    Conflict(#[from] ConflictReason),
    /// The request is authenticated but the actor lacks board authority.
    #[error(transparent)]
    Forbidden(#[from] ForbiddenReason),
    /// The authenticated agent may not change this field without local administration.
    #[error("this agent change requires the local administrator")]
    LocalAdminRequired,
    /// The request or its cross-entity references are invalid.
    #[error("invalid request: {0}")]
    Invalid(String),
    /// A stored text field would contain an agent token.
    #[error("remove the agent token from {field}")]
    TokenInText {
        /// Fixed schema field name, never caller text.
        field: &'static str,
    },
    /// The requested event cursor cannot be served; take a new snapshot.
    #[error("snapshot required")]
    SnapshotRequired,
    /// The backend cannot currently serve operations; retry may succeed.
    #[error("store unavailable: {0}")]
    Unavailable(String),
    /// The write may have committed.
    #[error("write outcome unknown")]
    WriteOutcomeUnknown,
    /// The workspace schema version differs from this binary.
    /// Non-retryable.
    #[error("schema mismatch: {0}")]
    SchemaMismatch(String),
    /// This store never serves the operation (a permanent gap, not a
    /// transient failure). The text is a fixed label chosen in code.
    #[error("not supported by this store: {0}")]
    Unsupported(&'static str),
    /// A `query_items` page used all of its time budget
    /// ([`board_core::limits::QUERY_PAGE_BUDGET_MS`]) and stopped. The same
    /// request will probably stop again: the caller narrows the filter or
    /// the scope.
    #[error("{0}")]
    QueryBudget(String),
    /// A `query_items` page waited for a free read connection until its
    /// deadline, and did not start. The page never ran: the caller sends the
    /// same request again after a short wait.
    #[error("{0}")]
    QueryBusy(String),
    /// An unexpected internal storage failure.
    #[error("internal store error: {0}")]
    Internal(String),
}

impl From<CoreError> for StoreError {
    fn from(error: CoreError) -> Self {
        Self::Invalid(error.to_string())
    }
}

mod delivery;
pub use delivery::{
    BATCH_FAILING_LIMIT_MS, CHANNEL_PROBE_INTERVAL_MS, ChannelExclusion, ChannelProbe,
    DeliveryBatch, DeliveryOutcome, HookMessages, WAIT_BACKOFF_CAP_MS,
};

/// Text-derived mention and change sibling keys stripped on redaction.
pub const TEXT_DERIVED_SIBLINGS: &[&str] = &[
    "mentioned",
    "unresolved_mentions",
    "unresolved_omitted",
    "not_subscribed",
    "mention_notices",
    "changes",
];

/// Removes [`TEXT_DERIVED_SIBLINGS`] from a stored item write reply for `id`.
pub fn strip_item_text_siblings(value: &mut serde_json::Value, id: &str) -> bool {
    let Some(map) = value.as_object_mut() else {
        return false;
    };
    let same = map.get("item").and_then(|v| v["id"].as_str()) == Some(id);
    if !same || map.contains_key("canonical") || map.contains_key("comment") {
        return false;
    }
    TEXT_DERIVED_SIBLINGS
        .iter()
        .fold(false, |changed, key| map.remove(*key).is_some() | changed)
}
