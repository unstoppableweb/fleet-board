//! Domain model for fleet-board: boards, statuses, task and project items,
//! agents, labels, validated inputs, cursors and events. No I/O or async.
//!
//! Other crates build on these types: the wire protocol serializes them, and
//! stores accept validated inputs from this crate.

pub mod agent;
pub mod appearance;
pub mod attachment;
pub mod board;
pub mod comment;
pub mod conflict;
pub mod cursor;
pub mod error;
pub mod event;
pub mod field;
pub mod filter;
pub mod id;
pub mod inbox;
pub mod input;
pub mod item;
pub mod label;
pub mod limits;
pub mod mention;
pub mod milestone;
pub mod page;
pub mod rank;
pub mod refs;
#[cfg(feature = "json-schema")]
mod schema;
pub mod secret;
pub mod signal;
pub mod stats;
pub mod status;
pub mod text;
pub mod time;
pub mod urgency;
pub mod wait;
pub mod wiki;

pub use agent::{
    ActorRef, Agent, AgentKind, AgentLookup, AgentName, AgentPatch, AgentRef, AgentState, Harness,
    NewAgent, Presence, PresenceRev, PresenceState, TokenDigest, strip_agent_presence,
    visit_agent_refs_mut,
};
pub use attachment::{Attachment, AttachmentName, BlobDigest, ContentType, Sha256Hex};
pub use board::{
    Board, BoardChange, BoardMember, BoardPatch, BoardRole, BoardSlug, BoardSummary, BoardWatch,
    BoardWatchLevel, BoardWithStatuses, EstimateScale, Instructions, MovePolicy, NewBoard,
};
pub use comment::{
    Comment, CommentBody, CommentKind, CommentRevision, DELETED_COMMENT_TEXT, ReactionName,
    ReactionSummary,
};
pub use conflict::ConflictReason;
pub use cursor::{Cursor, EventTag, Seq};
pub use error::CoreError;
pub use event::{
    ActivityFilters, ActivityKind, ActivityQuery, ActivityScope, ActivitySince,
    DescriptionRevision, Event, EventBody, EventKind, EventVia, HandOffReason, ItemBoardPosition,
    ItemChange, ItemSnapshot, LabelSnapshot, MAX_CLIENT_SESSION_BYTES, MoveReason,
    RelationChangeReason, ReleaseDetail, StatusSnapshot, Surface, WaitingSnapshot,
    is_valid_client_session, parse_client_session,
};
pub use field::{
    FieldFilter, FieldKey, FieldValue, FieldValueChange, ItemFields, LinkFilter,
    validate_field_patch, validate_fields,
};
pub use id::{
    AgentId, AttachmentId, BoardId, CommentId, LabelId, MessageId, MilestoneId, ProjectId,
    StatusId, StoreId, TaskId, WaitId,
};
pub use inbox::{
    DeliverySettings, DeliverySettingsPatch, InboxEvent, InboxEventBody, InboxSettings,
    InboxSettingsPatch, Message, MessageBody, MessageKind, MessageRef, MessageRemovalReason,
    MessageSubject, MessageSummary, Notification, NotificationChange, NotificationItemState,
    OverflowItemCount, Settings, SettingsPatch, SubscriptionSettings, SubscriptionSettingsPatch,
    Topic, notifications, overflow_digest, overflow_digest_counts, overflow_digest_top,
    quoted_items,
};
pub use inbox::{
    HIDDEN_BOARD_NOTICE_BODY, HIDDEN_BOARD_ONLY_NOTICE_BODY, HIDDEN_NOTICE_BODY,
    OVERFLOW_ITEMS_HEADING, removal_notice_with_claim_count, removal_notice_without_claims,
};
pub use input::{
    AddSubscribers, AnswerWait, ClaimItem, ClaimNext, ClaimNextOwner, ItemPatch, ItemQuery,
    ItemSort, LabelPatch, LabelQuery, MarkDuplicate, MoveTo, NewItem, NewLabel, NewStatus,
    Position, Precondition, ReleaseItem, RemoveSubscribers, SetOwner, SetSubscriptionLevel,
    SetWaiting, StatusMessage, StatusPatch,
};
pub use item::{
    ClearedItemAssociations, ClearedRelation, CreatorLevel, DependencyRef, DependencyTransfer,
    Description, DueDate, DueMark, DuplicateOf, Estimate, ItemBoard, ItemBoardMoved,
    ItemBoardSource, ItemCard, ItemDetail, ItemId, ItemKey, ItemKind, ItemRelations, ItemTitle,
    Link, LinkKind, LinkTarget, NotRepointed, NotSubscribedRelation, OwnerFilter, Priority,
    RefItem, RelatedItem, Relation, RelationKind, RelationRecord, RelationRecordKind,
    RelationSubscriberReason, RepointReason, ResolvedRef, SubscriptionLevel, SubscriptionRef,
    TitleQuery, WaitingQuestion,
};
pub use label::{Label, LabelAppliesTo, LabelCatalogEntry, LabelName, LabelRef};
pub use mention::{
    ItemMention, MAX_DISTINCT_MENTIONS, MAX_MENTION_OCCURRENCES, MAX_REPORTED_UNRESOLVED,
    MentionCandidate, MentionChange, MentionListItem, MentionNotice, MentionNoticeStatus,
    MentionOccurrence, MentionOutcome, MentionSource, NotSubscribed, NotSubscribedReason,
    ParsedMentions, UnresolvedMention, UnresolvedMentionReason, parse_mentions,
};
pub use milestone::{
    MilestoneCatalog, MilestoneCounts, MilestoneName, MilestoneRef, MilestoneRow, ProjectMilestone,
};
pub use page::{Page, PageRequest, PageToken};
pub use rank::Rank;
pub use refs::{BoardRef, ItemRef, PullRequestRef, RepoRef, StatusRef};
pub use secret::holds_token;
pub use signal::SignalPid;
pub use stats::{Stats, StatsDay, StatsTruncated, StatsTruncation};
pub use status::{Color, Status, StatusCategory, StatusName, StatusRole, default_statuses};
pub use text::{Fingerprint, IdempotencyKey};
pub use time::Timestamp;
pub use urgency::{
    DeliveryLane, DeliveryPrefs, DeliveryPrefsPatch, RecipientRole, Urgency, classify,
};
pub use wait::{
    ResolvedWaitAnswer, ResolvedWaitOption, StructuredWaitAnswers, WaitAnswer, WaitCardEntry,
    WaitClearKind, WaitOption, WaitQuestion, WaitRead, WaitState, WaitView,
    normalize_wait_clear_reason, render_wait_answers, render_wait_questions, resolve_wait_answers,
    wait_question_preview,
};
pub use wiki::{WikiLimits, WikiPath};

/// Delivery channel configuration and safe notification payloads.
pub mod delivery;
pub use delivery::{
    DELIVERY_REPORT_ACTED_WINDOW_MS, DeliveryChannel, DeliveryChannelKind,
    DeliveryChannelRegistration, DeliveryChannelState, DeliveryContent, DeliveryFailure,
    DeliveryFailureDetail, DeliveryFailureReason, DeliveryMessage, DeliveryPayload, DeliveryReach,
    DeliveryReport, DeliveryReportRow, DeliveryResult, DeliverySummary, FleetSessionState,
    HookCursor, HookSession, LastDelivery, ReachState, RepointRefused, RepointRefusedReason,
    UNTRUSTED_INPUT_PREAMBLE, WebhookFormat, comment_notice_author, untrusted_preamble,
};
