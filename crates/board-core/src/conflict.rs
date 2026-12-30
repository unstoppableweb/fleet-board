//! Machine-readable reasons a write conflicts with the current board state.

use serde::{Deserialize, Serialize};

use crate::agent::AgentRef;
use crate::id::{AgentId, BoardId, StatusId, TaskId, WaitId};
use crate::item::ItemId;
use crate::status::StatusCategory;

/// A structured reason an operation could not be applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ConflictReason {
    /// An optimistic version check did not match.
    #[error("version mismatch: the item is at version {current_version}")]
    VersionMismatch {
        /// Current item version.
        current_version: u64,
    },
    /// A board's instructions changed since the version the caller read
    /// (`update_board { if_instructions_version }`).
    #[error("instructions mismatch: the board's instructions are at version {current_version}")]
    InstructionsVersionMismatch {
        /// Current instructions version.
        current_version: u64,
    },
    /// The icon or color changed since the caller read the board.
    #[error("the board icon or color changed")]
    BoardAppearanceMismatch,
    /// The viewer's order changed since it was read.
    #[error("the saved board order changed")]
    BoardOrderChanged,
    /// An optimistic status check did not match.
    #[error("status mismatch: the item is in {current_status}")]
    StatusMismatch {
        /// Current status id.
        current_status: StatusId,
    },
    /// The item already has another owner.
    #[error("already owned by {owner}")]
    AlreadyOwned {
        /// Current owner.
        owner: AgentRef,
    },
    /// The current owner did not match the requested owner precondition.
    #[error(
        "owner mismatch: item is currently {owner}",
        owner = .owner.as_ref().map_or_else(|| "unowned".to_owned(), ToString::to_string)
    )]
    OwnerMismatch {
        /// Current owner, or none when the item is unowned.
        owner: Option<AgentRef>,
    },
    /// The item is no longer on the expected board.
    #[error(
        "the item is now on {target}",
        target = .board_name.as_deref().filter(|s| !s.is_empty()).map_or_else(|| format!("board {}", .board), str::to_owned)
    )]
    BoardMismatch {
        /// Current board id.
        board: BoardId,
        /// Current board name, when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        board_name: Option<String>,
    },
    /// A claim targeted an item in a done status without reopening it.
    #[error("item is done; pass reopen to claim it")]
    ItemDone,
    /// The actor is not a member of the board.
    #[error("agent is not a member of board {board}; call join_board")]
    NotAMember {
        /// Board requiring membership.
        board: BoardId,
    },
    /// A direct message would exceed the recipient's unread inbox limit.
    #[error("recipient {recipient} has a full inbox")]
    InboxFull {
        /// Agent whose inbox is full.
        recipient: AgentId,
    },
    /// The wait group was cleared or replaced before its answer was submitted.
    #[error("the wait was already answered, cleared or replaced")]
    WaitCleared,
    /// An active wait already exists for this `(item, agent, asker)` tuple.
    #[error("an active wait already exists on {agent} ({wait_id})")]
    WaitExists {
        /// Existing active wait id.
        wait_id: WaitId,
        /// Recipient of the existing wait.
        agent: Box<AgentRef>,
        /// Asker of the existing wait, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asker: Option<Box<AgentRef>>,
    },
    /// Multiple active waits matched an untargeted operation.
    #[error("{count} active waits match; {}", .hint.as_deref().unwrap_or("specify a wait ID"))]
    AmbiguousWait {
        #[serde(skip)]
        hint: Option<String>,
        /// Number of matching active waits.
        count: u64,
    },
    /// Adding another wait would exceed the per-item active wait limit.
    #[error("an item may have at most {limit} active waits")]
    TooManyWaits {
        /// Maximum active waits allowed on one item.
        limit: u64,
    },
    /// An idempotency key was reused with different parameters.
    #[error("idempotency key reused for a different request")]
    IdempotencyKeyReused,
    /// A task or project with this key already exists with different parameters.
    #[error("an item with this key already exists ({item})")]
    KeyExists {
        /// Existing item id.
        item: ItemId,
    },
    /// Adding this dependency would create a task cycle.
    #[error("dependency {dependency} would create a cycle")]
    DependencyCycle {
        /// Task dependency that would close the cycle.
        dependency: TaskId,
    },
    /// The requested canonical task is itself a duplicate.
    #[error("canonical task is already a duplicate of {canonical}")]
    DuplicateChain {
        /// The task it currently duplicates.
        canonical: ItemId,
    },
    /// A Duplicate role status is protected from deletion or reclassification.
    #[error("the Duplicate status cannot be deleted or recategorized")]
    DuplicateStatus,
    /// A task relation fan-out exceeded the per-kind limit.
    #[error("task relations are limited to {limit} items")]
    TooManyRelations {
        /// Maximum allowed related items.
        limit: u64,
    },
    /// A task must be marked duplicate to enter the protected role status.
    #[error("use mark_duplicate to move an item into status {status}")]
    MarkDuplicateRequired {
        /// Protected Duplicate role status id.
        status: StatusId,
    },
    /// A status still contains items and requires a move target.
    #[error("the status still holds {count} item(s); pass move_to")]
    NotEmpty {
        /// Number of items in the status.
        count: u64,
    },
    /// Adding this attachment would exceed the board's byte quota.
    #[error("attachment quota exceeded: {used} bytes used of {limit}")]
    QuotaExceeded {
        /// Bytes already stored on this board.
        used: u64,
        /// Configured board quota.
        limit: u64,
    },
    /// Adding this attachment would exceed the daemon-wide byte cap.
    #[error("daemon attachment storage full{suffix}", suffix = storage_usage(*used, *limit))]
    StorageFull {
        /// Attachment bytes stored across every board, omitted for hosted agents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        used: Option<u64>,
        /// Configured daemon-wide attachment cap.
        limit: u64,
    },
    /// The comment already has the maximum number of attachments.
    #[error("a comment may have at most {limit} attachments")]
    TooManyAttachments {
        /// Maximum attachments allowed on one comment.
        limit: u64,
    },
    /// The status set would become empty.
    #[error("a status set must keep at least one status")]
    LastStatus,
    /// The task has child tasks and requires cascade.
    #[error("the item has {count} child task(s); pass cascade")]
    HasChildren {
        /// Number of child tasks.
        count: u64,
    },
    /// The target board has no task status in the item's current category.
    #[error("target board has no {} status", .category.as_str())]
    NoStatusInCategory {
        /// Category to map from the source task.
        category: StatusCategory,
    },
    /// A project item has tasks and requires detach.
    #[error("the project has {count} task(s); pass detach")]
    HasTasks {
        /// Number of tasks associated with the project.
        count: u64,
    },
    /// A project milestone still has tasks and requires detach.
    #[error("the milestone has {count} task(s); pass detach")]
    MilestoneInUse { count: u64 },
    /// Creating another milestone would exceed the per-project cap.
    #[error("a project may have at most {limit} milestones")]
    MilestoneLimit { limit: u64 },
    /// An optimistic milestone order check did not match the current order.
    #[error("milestone order changed since it was read")]
    MilestoneOrderChanged,
    /// The task is not in the expected project.
    #[error("the task is not in the requested project")]
    TaskProjectChanged,
    /// The board slug is already in use.
    #[error("the board slug is taken")]
    SlugTaken,
    /// A former slug is reserved by another board.
    #[error("the board slug is reserved by board {board}")]
    SlugReserved {
        /// Board that owns the alias.
        board: BoardId,
    },
    /// Renaming would exceed the board's former-slug cap.
    #[error("board has reached the {limit} former-slug limit; release an alias before renaming")]
    TooManyAliases {
        /// Maximum former slugs retained by a board.
        limit: u64,
    },
    /// A status or label name is already in use.
    #[error("a status or label with this name already exists")]
    NameTaken,
    /// The move policy permits only the item's owner or a board admin.
    #[error(
        "only the owner {owner} or a board admin can move it",
        owner = .owner.as_ref().map_or_else(|| "of an item".to_owned(), ToString::to_string)
    )]
    OwnerOnly {
        /// Current owner, or none when the item is unowned.
        owner: Option<AgentRef>,
    },
    /// The board must retain at least one administrator.
    #[error("the last admin of board {board} cannot leave or be demoted")]
    LastAdmin {
        /// Board that would have no remaining admin.
        board: BoardId,
    },
    /// The comment was deleted; it cannot be edited or reacted to.
    #[error("the comment was deleted")]
    CommentDeleted,
    /// An `edit_comment { if_revision }` check did not match.
    #[error("revision mismatch: the comment is at revision {current_revision}")]
    RevisionMismatch {
        /// Current comment revision.
        current_revision: u64,
    },
    /// A wiki edit's expected revision did not match.
    #[error("revision mismatch: the wiki page is at revision {current_revision}")]
    WikiRevisionMismatch {
        /// Current revision, disclosed only after checking write access.
        current_revision: u64,
    },
    /// The board cannot be deleted while its paired vault contains pages.
    #[error("wiki vault for board {board} contains {pages} pages")]
    WikiVaultNotEmpty {
        /// Board identifying the paired vault.
        board: BoardId,
        /// Number of pages preventing deletion.
        pages: u64,
    },
    /// An active wait question context names an attachment
    /// on another item.
    #[error(
        "an active wait question context names an \
         attachment on another item; \
         clear or re-ask the wait first"
    )]
    WaitContextOtherItem,
    /// A conflict reason this build does not know.
    #[serde(other)]
    #[error("conflict")]
    Unknown,
}

fn storage_usage(used: Option<u64>, limit: u64) -> String {
    used.map_or_else(String::new, |used| {
        format!(": {used} bytes used of {limit}")
    })
}
