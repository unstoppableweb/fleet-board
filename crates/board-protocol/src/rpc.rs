//! Typed RPC envelopes and method parameters/results (§4).

use std::fmt;

use serde::de::DeserializeOwned;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};

use board_core::{
    ActivityKind, ActivitySince, Agent, AgentId, AgentKind, AgentLookup, AgentName, AgentRef,
    AgentState, Attachment, AttachmentId, Board, BoardMember, BoardRef, BoardRole, BoardSlug,
    BoardWatch, BoardWatchLevel, Color, Comment, CommentBody, CommentId, CommentKind,
    CommentRevision, Cursor, Description, DescriptionRevision, Fingerprint, Harness,
    IdempotencyKey, Instructions, ItemCard, ItemDetail, ItemKey, ItemKind, ItemRef, ItemSort,
    Label, LabelAppliesTo, LabelName, LabelRef, Link, MentionListItem, MentionOutcome,
    MilestoneCounts, MilestoneId, MilestoneName, MilestoneRow, MovePolicy, Page, PageToken,
    Presence, PresenceRev, PresenceState, Priority, ProjectMilestone, ReactionName,
    ReactionSummary, Status, StatusCategory, StatusName, StatusRef, StoreId, SubscriptionLevel,
    Timestamp, WaitAnswer, WaitId, WaitQuestion, WaitingQuestion,
};

pub use crate::delivery::{
    AckInboxHookParams, AckInboxHookResult, DeliveryReportParams, InboxHookParams, InboxHookResult,
    TestDeliveryParams, TestDeliveryResult,
};
use crate::error::ApiError;
use crate::event::EventEnvelope;
pub use crate::inbox::{
    GetSettingsParams, InboxAfterParams, InboxCounts, InboxCountsParams, InboxEventBatch,
    InboxPage, ListInboxParams, MarkReadParams, MarkReadResult, MessageSent, ReadMessagesParams,
    ReadMessagesResult, SendMessageParams, SetSettingsParams, SettingsResult, SettingsWritten,
};
use crate::serde_util::double_option;

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates take a reference"
)]
fn is_false(value: &bool) -> bool {
    !value
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates take a reference"
)]
fn is_rank_sort(sort: &ItemSort) -> bool {
    *sort == ItemSort::Rank
}

/// Metadata shared by every RPC request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestMeta {
    /// Client key for safely retrying a mutation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<IdempotencyKey>,
    /// Agent to record as the actor when the local administrator makes the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<AgentId>,
}

/// A typed method description consumed by protocol-aware clients.
pub trait Method {
    /// Name in the request method field.
    const NAME: &'static str;
    /// Whether the call changes persisted state.
    const MUTATES: bool;
    /// Typed request params.
    type Params: Serialize + DeserializeOwned;
    /// Typed response result.
    type Result: Serialize + DeserializeOwned;
}

/// RPC method names supported by this crate, in manifest order.
pub const METHOD_NAMES: [&str; 113] = [
    "daemon_status",
    "shutdown",
    "register_agent",
    "whoami",
    "get_agent",
    "get_presence",
    "list_agents",
    "update_agent",
    "repoint_fleet_channel",
    "rotate_agent_token",
    "disable_agent",
    "create_board",
    "list_boards",
    "get_board",
    "update_board",
    "release_board_alias",
    "delete_board",
    "join_board",
    "leave_board",
    "add_member",
    "remove_member",
    "watch_board",
    "unwatch_board",
    "list_board_watches",
    "get_board_order",
    "set_board_order",
    "list_members",
    "set_member_role",
    "list_statuses",
    "create_status",
    "update_status",
    "reorder_statuses",
    "delete_status",
    "create_label",
    "list_labels",
    "update_label",
    "delete_label",
    "create_item",
    "get_item",
    "resolve_items",
    "favorite",
    "unfavorite",
    "list_favorites",
    "list_items",
    "find_items",
    "mentions_of",
    "get_unified_column",
    "parse_filter",
    "query_items",
    "facet_counts",
    "stats",
    "get_board_view",
    "update_item",
    "move_item",
    "move_item_board",
    "mark_duplicate",
    "relate_items",
    "unrelate_items",
    "set_owner",
    "set_waiting",
    "clear_waiting",
    "answer_wait",
    "reactivate_wait",
    "get_wait",
    "add_subscribers",
    "set_subscription_level",
    "remove_subscribers",
    "claim_item",
    "claim_next_task",
    "claim_next_owned_task",
    "release_item",
    "heartbeat_item",
    "delete_item",
    "item_history",
    "activity",
    "get_description_revision",
    "purge_description_revisions",
    "add_comment",
    "list_comments",
    "list_attachments",
    "get_attachment",
    "delete_attachment",
    "backup",
    "events_after",
    "send_message",
    "list_inbox",
    "read_messages",
    "mark_read",
    "inbox_counts",
    "inbox_after",
    "get_settings",
    "set_settings",
    "test_delivery",
    "delivery_report",
    "inbox_hook",
    "ack_inbox_hook",
    "list_thread",
    "resolve_thread",
    "reopen_thread",
    "edit_comment",
    "list_comment_revisions",
    "delete_comment",
    "purge_comment_revisions",
    "react",
    "unreact",
    "list_reactions",
    "get_comment",
    "list_project_milestones",
    "create_project_milestone",
    "rename_project_milestone",
    "reorder_project_milestones",
    "delete_project_milestone",
    "set_task_milestone",
];

macro_rules! method {
    ($marker:ident, $name:literal, $mutates:expr, $params:ty, $result:ty) => {
        #[doc = concat!("Typed method marker for `", $name, "`.")]
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct $marker;

        impl Method for $marker {
            const NAME: &'static str = $name;
            const MUTATES: bool = $mutates;
            type Params = $params;
            type Result = $result;
        }
    };
}

/// Parameters for `daemon_status`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusParams {}

/// Parameters for `shutdown`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownParams {}

/// Parameters for `register_agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterAgentParams {
    /// Unique agent name.
    pub name: AgentName,
    /// Optional parent identity that registered this delegate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<AgentLookup>,
    /// Optional lifetime in seconds (60 through 2,592,000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    /// Identity kind; absent values default at the daemon edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AgentKind>,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional execution harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<Harness>,
    /// Optional harness-specific reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_ref: Option<String>,
    /// Administrator-approved push channels; omitted for no channels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery_channels: Vec<board_core::DeliveryChannelRegistration>,
}

/// Parameters for `whoami`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoamiParams {}

/// Parameters for the authenticated viewer's board order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetBoardOrderParams {}

/// A replacement order from a known revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetBoardOrderParams {
    /// Board IDs in display order.
    pub ids: Vec<board_core::BoardId>,
    /// Revision from the last read or successful save.
    pub if_revision: i64,
}

/// The revision saved by the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardOrderSaved {
    /// The saved revision.
    pub revision: i64,
}

/// Parameters for `get_agent`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetAgentParams {
    /// Agent id, name or @name.
    pub agent: AgentLookup,
}

/// Parameters for `get_presence`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetPresenceParams {
    /// Distinct agent ids to look up (1–200).
    pub agents: Vec<AgentId>,
}

/// Parameters for `list_agents`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAgentsParams {
    /// Maximum agents to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
    /// Filter by up to 16 daemon-derived presence states; duplicates are
    /// ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<Vec<PresenceState>>,
    /// Filter to agents who belong to this board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardRef>,
    /// Return only direct delegates of this agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<AgentLookup>,
}

/// Parameters for `repoint_fleet_channel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepointFleetChannelParams {
    /// Target agent; absence means the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentLookup>,
    /// Stable channel id.
    pub channel: String,
    /// Strictly validated fleet session reference.
    pub session: String,
}

/// Parameters for `update_agent`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAgentParams {
    /// Target agent; absence means the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentLookup>,
    /// New display name, null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<Option<String>>,
    /// New harness, null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub harness: Option<Option<Harness>>,
    /// New harness reference, null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub harness_ref: Option<Option<String>>,
    /// Replace every channel; an empty array removes all channels. Local administrator only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_channels: Option<Vec<board_core::DeliveryChannelRegistration>>,
    /// Change delivery lanes and digests (feature `delivery.lanes`): each
    /// present field replaces that field. The agent itself or the local
    /// administrator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_prefs: Option<board_core::DeliveryPrefsPatch>,
}

/// Parameters for `rotate_agent_token`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotateAgentTokenParams {
    /// Target agent; absence means the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentLookup>,
}

/// Parameters for `disable_agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisableAgentParams {
    /// Agent id, name or @name.
    pub agent: AgentLookup,
}

/// One initial status supplied when creating a board.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewStatusParam {
    /// Display name.
    pub name: StatusName,
    /// Stable category.
    pub category: StatusCategory,
    /// Optional display color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
}

/// Parameters for `create_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateBoardParams {
    /// Unique board slug.
    pub slug: BoardSlug,
    /// Display name; absent defaults to the slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional Lucide icon name (feature `board.appearance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Optional hex color, #rgb or #rrggbb (feature `board.appearance`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Initial orchestration instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Instructions>,
    /// Initial ordered task statuses; absent uses task defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_statuses: Option<Vec<NewStatusParam>>,
    /// Initial ordered project statuses; absent uses project defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_statuses: Option<Vec<NewStatusParam>>,
}

/// Parameters for `list_boards`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListBoardsParams {
    /// Return only boards the authenticated agent belongs to when true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<bool>,
    /// Maximum boards to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `get_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetBoardParams {
    /// Board id or slug.
    pub board: BoardRef,
}

/// Parameters for `update_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateBoardParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// New unique slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<BoardSlug>,
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// New instructions; an empty string clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Instructions>,
    /// New policy for moves and releases of owned items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_policy: Option<MovePolicy>,
    /// New estimate scale (feature `item.estimate`). Board admins
    /// only. Stored estimates do not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_scale: Option<board_core::EstimateScale>,
    /// New Lucide icon name. Null clears it (feature `board.appearance`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
    pub icon: Option<Option<String>>,
    /// New hex color, #rgb or #rrggbb. Null clears it (feature `board.appearance`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<Color>"))]
    pub color: Option<Option<Color>>,
    /// Text appended to the current instructions as a new paragraph, in the
    /// write transaction (one blank line between; whitespace-only text is
    /// refused). Exclusive with `instructions`. Announced by the
    /// `board.instructions_edit` feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_instructions: Option<String>,
    /// Applies the update only while the instructions are at this version
    /// (`conflict/instructions_version_mismatch` otherwise). Requires
    /// `instructions` or `append_instructions`. Announced by the
    /// `board.instructions_edit` feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_instructions_version: Option<u64>,
    /// The expected icon and color, including defaults (feature `board.appearance_guard`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub if_appearance: Option<board_core::appearance::BoardAppearance>,
}

/// Parameters for `release_board_alias`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseBoardAliasParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Former slug to release.
    pub alias: BoardSlug,
}

/// Parameters for `delete_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteBoardParams {
    /// Board id or slug.
    pub board: BoardRef,
}

/// Parameters for `join_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinBoardParams {
    /// Board id or slug.
    pub board: BoardRef,
}

/// Parameters for `leave_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaveBoardParams {
    /// Board id or slug.
    pub board: BoardRef,
}

/// Parameters for `add_member`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddMemberParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Registered agent id or name.
    pub agent: AgentLookup,
    /// Role to assign; absent defaults to `member`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<BoardRole>,
}

/// Parameters for `remove_member`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveMemberParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Member id or name.
    pub agent: AgentLookup,
    /// Release the member's open claims on this board as part of removal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<bool>,
}

/// Parameters for `watch_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchBoardParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Notification level; absent selects `new`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<BoardWatchLevel>,
}

/// Parameters for `unwatch_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwatchBoardParams {
    /// Board id or slug.
    pub board: BoardRef,
}

/// Parameters for `list_board_watches`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListBoardWatchesParams {
    /// Maximum watches to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `list_members`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMembersParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Maximum members to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `set_member_role`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMemberRoleParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Member id or name.
    pub agent: AgentLookup,
    /// Authority to grant.
    pub role: BoardRole,
}

/// Parameters for `list_statuses`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListStatusesParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Which status set to list.
    pub kind: ItemKind,
}

/// Parameters for `create_status`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateStatusParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Which status set to update.
    pub kind: ItemKind,
    /// Display name.
    pub name: StatusName,
    /// Stable category.
    pub category: StatusCategory,
    /// Optional display color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Insert after this status; absent appends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<StatusRef>,
}

/// Parameters for `update_status`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatusParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Which status set to update.
    pub kind: ItemKind,
    /// Status id or name.
    pub status: StatusRef,
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<StatusName>,
    /// New category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<StatusCategory>,
    /// New color, null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<Color>"))]
    pub color: Option<Option<Color>>,
}

/// Parameters for `reorder_statuses`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReorderStatusesParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Which status set to reorder.
    pub kind: ItemKind,
    /// Status refs in final order.
    pub order: Vec<StatusRef>,
}

/// Parameters for `delete_status`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteStatusParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Which status set to update.
    pub kind: ItemKind,
    /// Status id or name to delete.
    pub status: StatusRef,
    /// Destination for contained items, if needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_to: Option<StatusRef>,
}

/// Parameters for `create_label`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateLabelParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Display name.
    pub name: LabelName,
    /// Optional CSS hex color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Optional markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional exclusive-group label id or name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<LabelRef>,
    /// Item kinds accepted by the label; absent means any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<LabelAppliesTo>,
}

/// Parameters for `list_labels`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListLabelsParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Maximum labels to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `update_label`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateLabelParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Label id or name.
    pub label: LabelRef,
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<LabelName>,
    /// New color, null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<Color>"))]
    pub color: Option<Option<Color>>,
    /// New description, null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
    pub description: Option<Option<String>>,
    /// New group id/name, null removes grouping.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<LabelRef>"))]
    pub group: Option<Option<LabelRef>>,
    /// New accepted item kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<LabelAppliesTo>,
}

/// Parameters for `delete_label`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteLabelParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Label id or name.
    pub label: LabelRef,
}

/// Parameters for `list_project_milestones`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListProjectMilestonesParams {
    pub project: ItemRef,
}

/// Parameters for `create_project_milestone`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProjectMilestoneParams {
    pub project: ItemRef,
    pub name: MilestoneName,
}

/// Parameters for `rename_project_milestone`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameProjectMilestoneParams {
    pub project: ItemRef,
    pub milestone: MilestoneId,
    pub name: MilestoneName,
}

fn de_milestone_order<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<MilestoneId>, D::Error> {
    struct Seq;
    impl<'de> serde::de::Visitor<'de> for Seq {
        type Value = Vec<MilestoneId>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let max = board_core::limits::MAX_PROJECT_MILESTONES;
            write!(f, "at most {max} milestone ids")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let max = board_core::limits::MAX_PROJECT_MILESTONES;
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(max));
            while let Some(id) = seq.next_element()? {
                if out.len() == max {
                    return Err(serde::de::Error::invalid_length(max + 1, &self));
                }
                out.push(id);
            }
            Ok(out)
        }
    }
    d.deserialize_seq(Seq)
}

fn de_opt_milestone_order<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<MilestoneId>>, D::Error> {
    #[derive(Deserialize)]
    struct Bounded(#[serde(deserialize_with = "de_milestone_order")] Vec<MilestoneId>);
    Ok(Option::<Bounded>::deserialize(d)?.map(|v| v.0))
}

/// Parameters for `reorder_project_milestones`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReorderProjectMilestonesParams {
    pub project: ItemRef,
    #[serde(deserialize_with = "de_milestone_order")]
    pub order: Vec<MilestoneId>,
    #[serde(
        default,
        deserialize_with = "de_opt_milestone_order",
        skip_serializing_if = "Option::is_none"
    )]
    pub if_order: Option<Vec<MilestoneId>>,
}

/// Parameters for `delete_project_milestone`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteProjectMilestoneParams {
    pub project: ItemRef,
    pub milestone: MilestoneId,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detach: bool,
}

/// Parameters for `set_task_milestone`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTaskMilestoneParams {
    pub task: ItemRef,
    pub project: ItemRef,
    #[serde(default)]
    pub milestone: Option<MilestoneId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_status: Option<StatusRef>,
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// A position relative to items in the target column.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionParam {
    /// Insert at the start.
    Top,
    /// Insert at the end.
    Bottom,
    /// Insert before this item.
    Before(ItemRef),
    /// Insert after this item.
    After(ItemRef),
}

/// Parameters for `create_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateItemParams {
    /// Project-only icon and color (feature `project.appearance`).
    #[serde(flatten)]
    pub appearance: board_core::appearance::ProjectAppearance,
    /// Board id or slug.
    pub board: BoardRef,
    /// Whether this is a task or project item.
    pub kind: ItemKind,
    /// Item title.
    pub title: board_core::ItemTitle,
    /// Markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Description>,
    /// Initial status; absent uses the kind's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusRef>,
    /// Initial position within the status column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<PositionParam>,
    /// Initial owner; absent leaves the item unowned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentLookup>,
    /// Initial subscribers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribers: Vec<AgentLookup>,
    /// Initial priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// Initial estimate in points (feature `item.estimate`). The
    /// board's scale must accept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<board_core::Estimate>,
    /// Initial due date, `YYYY-MM-DD` (feature `item.due`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<board_core::DueDate>,
    /// Labels to apply by id or name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<LabelRef>,
    /// Create missing label names in the same write.
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_missing: bool,
    /// Links to attach.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// Free-form fields (at most 32).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub fields: board_core::ItemFields,
    /// Pull-request references to attach to a task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<String>,
    /// Client key unique across both item kinds on the board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<ItemKey>,
    /// Associated project item, when this is a task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ItemRef>,
    /// Parent task, when this is a task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ItemRef>,
    /// Tasks this task depends on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<ItemRef>,
    /// How the creator is subscribed: `all`, `status` or `none` (not
    /// subscribed); omitted, the daemon's `subscription.creator_level`
    /// setting (feature `item.creator_subscription`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_level: Option<board_core::CreatorLevel>,
}

/// Parameters for `get_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetItemParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
}

/// Parameters for `resolve_items` (feature `item.resolve_refs`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveItemsParams {
    /// 1 to 100 item references, each in a form that `get_item` takes (an
    /// item id, `<board>#<number>` or `<board>/<key>`). A reference stays
    /// text here: one that does not parse or is too long is left out of the
    /// result, not refused.
    pub refs: Vec<String>,
}

/// Parameters for `favorite` and `unfavorite` (feature `favorites.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FavoriteParams {
    /// A readable task or project.
    pub item: ItemRef,
}

/// Parameters for `list_favorites` (feature `favorites.v1`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListFavoritesParams {
    /// Exact lookup, mutually exclusive with both page controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<board_core::ItemId>,
    /// Page size, 1 to 200, default 50.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Continue after the preceding page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `list_items`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListItemsParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Item kind.
    pub kind: ItemKind,
    /// Optional status filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusRef>,
    /// Filter by owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentLookup>,
    /// Include unowned items only.
    #[serde(default)]
    pub unowned: bool,
    /// Only items this agent subscribes to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber: Option<AgentLookup>,
    /// Only tasks associated with this project item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ItemRef>,
    /// Item must carry this label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<LabelRef>,
    /// Only child tasks of this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ItemRef>,
    /// Filter by open dependency state (`true` is blocked, `false` unblocked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<bool>,
    /// Filter by one exact pull-request reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    /// Filter by any pull request in this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Items carrying every one of these exact `key=value` fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field: Vec<board_core::FieldFilter>,
    /// Only owned items whose later assignment or activity time is older than this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_for_secs: Option<u64>,
    /// Only items whose owner agent is in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_state: Option<AgentState>,
    /// Result ordering; omitted means status/rank order.
    #[serde(default, skip_serializing_if = "is_rank_sort")]
    pub sort: ItemSort,
    /// Maximum items to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `find_items`, which searches across every board.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindItemsParams {
    /// Filter by one exact pull-request reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    /// Filter by any pull request in this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Items carrying every one of these exact `key=value` fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field: Vec<board_core::FieldFilter>,
    /// Items carrying this exact `kind=target` link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<board_core::LinkFilter>,
    /// Items this agent owns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentLookup>,
    /// Items this agent subscribes to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber: Option<AgentLookup>,
    /// Items waiting on this agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<AgentLookup>,
    /// Items whose status has this category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<board_core::StatusCategory>,
    /// Items with a current mention of this agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentioned: Option<AgentLookup>,
    /// Only owned items whose later assignment or activity time is older than this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_for_secs: Option<u64>,
    /// Only items whose owner agent is in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_state: Option<AgentState>,
    /// Items whose title contains this text, ignoring case (1 to 256
    /// characters, feature `item.title_search`). Combines with every other
    /// criterion; rank sort only. A title search reads a bounded number of
    /// items per request, so a page may be short and still carry `next`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Only items of this kind (feature `item.title_search`; not a criterion
    /// on its own).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// This board's matches first, then the other boards' (feature
    /// `item.title_search`; rank sort only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer_board: Option<BoardRef>,
    /// Result ordering; omitted means the existing board/number order.
    #[serde(default, skip_serializing_if = "is_rank_sort")]
    pub sort: ItemSort,
    /// Maximum items to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// One keyset-paged result from `find_items`.
pub type FindItemsResult = Page<ItemCard>;

/// Parameters for `mentions_of`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionsOfParams {
    /// Agent whose current mentions are listed; defaults to the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentLookup>,
    /// Maximum mentions to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// One keyset-paged result from `mentions_of`.
pub type MentionsOfResult = Page<MentionListItem>;

/// Parameters for `get_unified_column`, one status-category column across
/// boards (feature `board.unified_column`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetUnifiedColumnParams {
    /// The status category whose tasks are listed; never `unknown`.
    pub category: board_core::StatusCategory,
    /// Only these boards (ids or slugs); omitted or empty means every board.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<BoardRef>,
    /// Maximum cards to return (the board view's caps: default 50, at most 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// One keyset-paged result from `get_unified_column`: task cards ordered by
/// priority (urgent first), then board slug, then status position, then rank.
pub type UnifiedColumnResult = Page<ItemCard>;

/// Parameters for `parse_filter`: the filter language's one parser, shared
/// by the UI, the CLI and MCP.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseFilterParams {
    /// The filter in its text form.
    pub text: String,
    /// Resolve names against these boards (ids or slugs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<BoardRef>,
    /// Resolve names against every board the caller can read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_boards: bool,
}

/// The result of `parse_filter`: the canonical text, the structure, each
/// condition's class, and (with `boards` or `all_boards`) the structure with
/// names resolved to ids. A syntax error is `invalid_request` with
/// `details.position` (a byte offset) and `details.expected`; a name the scope
/// doesn't have is `invalid_request` with `details.field` and `details.value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseFilterResult {
    /// The canonical text form.
    pub canonical: String,
    /// The structure: AND-ed terms of conditions and OR groups.
    pub filter: board_core::filter::FilterExpr,
    /// Each condition's class (card or server), in order, including those in groups.
    pub classes: Vec<board_core::filter::PredicateClass>,
    /// The structure with names resolved, when a scope was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<board_core::filter::ResolvedFilter>,
}

/// Parameters for `query_items` (feature `query`): the cards
/// of one kind that match a filter, on some boards or every board, in one
/// order, keyset-paged.
///
/// - The scope is `boards` (ids or slugs, at most 200) or `all_boards`,
///   exactly one of them. A `board:` condition narrows the scope and never
///   widens it.
/// - The filter is `filter` (the text form) or, on the RPC only,
///   `filter_expr` (the structure that the filter chips send), exactly one
///   of them. MCP clients send `filter`. The daemon parses and resolves both
///   the way `parse_filter` does, with the same error details.
/// - `order` defaults to `rank` for one board and `unified` otherwise.
///   `rank` across more than one board is `invalid_request`.
/// - With `group_by` (and optionally `sub_group_by`), the result lists the
///   groups, each with its key, its total and its first page of `limit`
///   cards (ARCHITECTURE §4, "Query items"). `rank` with a grouping other
///   than `status` is `invalid_request`.
/// - A later page of one group gives `group` (and `sub_group`) with `after`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryItemsParams {
    /// Only these boards (ids or slugs, at most 200). Give `boards` or
    /// `all_boards`, exactly one of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<BoardRef>,
    /// Every board the caller can read (`true`). Give `boards` or
    /// `all_boards`, exactly one of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_boards: bool,
    /// Tasks or projects.
    pub kind: ItemKind,
    /// The filter in its text form (`status:Todo owner:@me`). An empty text matches every item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// The filter as a structure (the filter chips send this).
    // MCP clients send the text form; the structure is the filter chips'.
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_expr: Option<board_core::filter::FilterExpr>,
    /// The order: `rank` (one board) or `unified`, each in one direction, or
    /// `priority`, `estimate`, `due`, `created`, `updated`, `status_changed`,
    /// `title`, `completed` or `waiting`, each with `_desc` for descending.
    /// `waiting` (when the wait started) needs a `waiting:` condition that
    /// names agents, such as `waiting:@me`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<board_core::filter::QueryOrder>,
    /// The reference date for `due:overdue` and `due:soon` (feature
    /// `query.due`): the caller's local date, `YYYY-MM-DD`. The daemon
    /// accepts only its own UTC date or one day before or after it
    /// (`invalid_request` otherwise), and uses its UTC date when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<board_core::DueDate>,
    /// Maximum cards to return (the board view's caps: default 50, at most 200).
    /// With a grouping, the maximum for each group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token from the same query. A group's token is
    /// valid only with that `group` and `sub_group` (else `invalid_request`).
    /// The token carries the first page's `today`, so a later page uses the
    /// same date; a later page that sends another `today` is
    /// `invalid_request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
    /// Group the cards: `status`, `status_category`, `owner`, `priority`,
    /// `label_group:NAME`, `project`, `parent` or `board`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<board_core::filter::GroupBy>,
    /// Group each group again, by another property.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_group_by: Option<board_core::filter::GroupBy>,
    /// Read one page of this group only: its `key`, or `none` for the group
    /// without a value. Needs `group_by`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Read one page of this sub-group of `group` only. Needs `sub_group_by`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_group: Option<String>,
}

/// The result of `query_items`: one keyset-paged list with the cursor its
/// snapshot is consistent with. Without `group_by`, or with `group`, it is a
/// page (`{items, next?, cursor}`). With `group_by` and no `group`, `items`
/// is empty and `groups` lists the groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryItemsResult {
    /// The cards, in the query's order (empty in a grouped result).
    pub items: Vec<ItemCard>,
    /// The token for the next page, absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<PageToken>,
    /// The cursor the snapshot is consistent with.
    pub cursor: Cursor,
    /// The groups, in the group order, with their totals and first pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<board_core::filter::ItemGroup>>,
    /// The limits left out some groups or sub-groups.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub groups_truncated: bool,
    /// The reference date the query used for `due:overdue` and `due:soon`
    /// (feature `query.due`): the caller's `today`, or the daemon's
    /// UTC date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<board_core::DueDate>,
}

impl From<Page<ItemCard>> for QueryItemsResult {
    fn from(page: Page<ItemCard>) -> Self {
        Self {
            items: page.items,
            next: page.next,
            cursor: page.cursor,
            groups: None,
            groups_truncated: false,
            today: None,
        }
    }
}

impl From<board_core::filter::GroupedPage> for QueryItemsResult {
    fn from(page: board_core::filter::GroupedPage) -> Self {
        Self {
            items: Vec::new(),
            next: None,
            cursor: page.cursor,
            groups: Some(page.groups),
            groups_truncated: page.truncated,
            today: None,
        }
    }
}

/// Parameters for `facet_counts` (feature `query`): the
/// count of cards for each value of one property, under the other active
/// filters. The scope, kind and filter are those of `query_items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetCountsParams {
    /// Only these boards (ids or slugs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<BoardRef>,
    /// Every board the caller can read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_boards: bool,
    /// Tasks or projects.
    pub kind: ItemKind,
    /// The filter in its text form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// The filter as a structure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_expr: Option<board_core::filter::FilterExpr>,
    /// The property to count: the values of `group_by`.
    pub property: board_core::filter::GroupBy,
    /// The reference date for `due:overdue` and `due:soon` (feature
    /// `query.due`), with the same rules as `query_items`' `today`: send the
    /// list's `today` so the counts describe the same cards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today: Option<board_core::DueDate>,
}

/// The result of `facet_counts`: `{values: [{key, name?, count}], total,
/// hidden_by_filters, truncated?, cursor}`.
pub type FacetCountsResult = board_core::filter::FacetCounts;

/// Parameters for `stats` (feature `stats`): day series of item counts and
/// activity over a date range, for the items that match the filters now.
/// Every filter uses the item's CURRENT board, project and owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsParams {
    /// Only these boards (ids or slugs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<BoardRef>,
    /// Every board. Exactly one of `boards` and `all_boards` is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_boards: bool,
    /// Only tasks in one of these projects (at most 50).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ItemRef>,
    /// Only items that one of these agents owns (at most 50).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<AgentLookup>,
    /// Tasks (the default) or projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// The first day of the range, in the caller's offset.
    pub from: board_core::DueDate,
    /// The last day of the range (at most 180 days in all).
    pub to: board_core::DueDate,
    /// The caller's offset from UTC in minutes, east positive (-840 to 840;
    /// default 0). A day starts at midnight in this offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz_offset_min: Option<i32>,
}

/// The result of `stats`: `{days: [{day, created, completed, scope, done,
/// comments, status_changes}], waits_open_now, truncated?, cursor}`.
pub type StatsResult = board_core::Stats;

/// Parameters for `get_board_view`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetBoardViewParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Which status set to include.
    pub kind: ItemKind,
    /// Maximum item cards per status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_status: Option<u32>,
}

/// Parameters for `update_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateItemParams {
    /// Project-only icon and color (feature `project.appearance`).
    #[serde(flatten)]
    pub appearance: board_core::appearance::ProjectAppearancePatch,
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// New title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<board_core::ItemTitle>,
    /// New markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Description>,
    /// New priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    /// New estimate in points, null clears it (feature
    /// `item.estimate`). The board's scale must accept a new value.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(
        feature = "json-schema",
        schemars(with = "Option<board_core::Estimate>")
    )]
    pub estimate: Option<Option<board_core::Estimate>>,
    /// New due date, `YYYY-MM-DD`, null clears it (feature
    /// `item.due`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(
        feature = "json-schema",
        schemars(with = "Option<board_core::DueDate>")
    )]
    pub due: Option<Option<board_core::DueDate>>,
    /// Labels to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_labels: Vec<LabelRef>,
    /// Labels to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_labels: Vec<LabelRef>,
    /// Create missing label names in the same write.
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_missing: bool,
    /// Links to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_links: Vec<Link>,
    /// Links to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_links: Vec<Link>,
    /// Fields to add or overwrite.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub set_fields: board_core::ItemFields,
    /// Field keys to remove.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub unset_fields: std::collections::BTreeSet<board_core::FieldKey>,
    /// Pull-request references to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_pull_requests: Vec<String>,
    /// Pull-request references to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_pull_requests: Vec<String>,
    /// Tasks to add as dependencies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_dependencies: Vec<ItemRef>,
    /// Tasks to remove from the dependency set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_dependencies: Vec<ItemRef>,
    /// New project association, null detaches it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<ItemRef>"))]
    pub project: Option<Option<ItemRef>>,
    /// New parent task, null detaches it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<ItemRef>"))]
    pub parent: Option<Option<ItemRef>>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Target status and position for `move_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveToParam {
    /// Destination status id or name.
    pub status: StatusRef,
    /// Position in the target column; absent appends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<PositionParam>,
}

/// Parameters for `move_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveItemParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Destination status and position.
    pub to: MoveToParam,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the item remains in this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_status: Option<StatusRef>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `move_item_board`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveItemBoardParams {
    /// Task id, board-local number or key.
    pub item: ItemRef,
    /// Destination board id or slug.
    pub to_board: BoardRef,
    /// Optional destination task status; absent maps by category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusRef>,
    /// Destination project, when the task should belong to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ItemRef>,
    /// Optional explanation for the move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Apply only when the task still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned task.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `mark_duplicate`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkDuplicateParams {
    /// Task to close as a duplicate.
    pub item: ItemRef,
    /// Canonical task.
    pub of: ItemRef,
    /// Move dependencies to the canonical after the task closes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub repoint_deps: bool,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Apply only when the duplicate has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the duplicate remains in this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_status: Option<StatusRef>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `relate_items` and `unrelate_items`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelateItemsParams {
    /// First task endpoint.
    pub a: ItemRef,
    /// Second task endpoint.
    pub b: ItemRef,
}

/// Parameters for `set_owner`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOwnerParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// New owner, or null to clear ownership.
    #[serde(default)]
    pub owner: Option<AgentLookup>,
    /// Explicitly replace an owner other than the caller.
    #[serde(default, skip_serializing_if = "is_false")]
    pub steal: bool,
    /// Optional explanation recorded on the owner-change event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `add_subscribers`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSubscribersParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Agent refs to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentLookup>,
    /// Level for new subscribers, or existing subscribers when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<SubscriptionLevel>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `set_subscription_level`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSubscriptionLevelParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Agent whose subscription level changes; defaults to the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentLookup>,
    /// New notification level.
    pub level: SubscriptionLevel,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `set_waiting`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetWaitingParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Active agent who is expected to respond.
    pub agent: AgentLookup,
    /// Question sent to that agent.
    pub question: WaitingQuestion,
    /// Structured question group; absent for a legacy plain wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<WaitQuestion>>,
    /// Allow a change of recipient for the asker's sole wait.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replace: bool,
    /// Replace only this existing active wait by the same asker for the same
    /// recipient (reserved). A missing or mismatched wait is
    /// `conflict/wait_cleared` and writes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub replace_wait: Option<WaitId>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `answer_wait`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerWaitParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Match your `agent.id` in `item.waits[]` and pass that entry’s `wait_id`,
    /// or the ID of your eligible ended wait. Omission is `invalid_request`.
    /// Optional in the serialized shape for protocol compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitId>,
    /// Answers in any order, one per question id.
    pub answers: Vec<WaitAnswer>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
}

/// Parameters for `clear_waiting`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearWaitingParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Match the intended `agent.id` in `item.waits[]` and pass that entry’s
    /// `wait_id` (`wait.identity`). An inactive ID gives `conflict/wait_cleared`.
    /// Omitting `wait` with multiple active waits gives `conflict/ambiguous_wait`.
    /// Other members must name the wait and request force (`wait.guard`).
    /// `if_version` works with or without `wait`, and a replacement wait
    /// changes the version. Every wait set after the change has a `wait_id`,
    /// and so does every structured wait, also one set before the change. Only
    /// a plain wait set before the change (before the daemon announced
    /// `wait.identity`) has none: for it, the guard is `if_version` (MCP and
    /// RPC, and `--if-version` in the CLI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitId>,
    /// Target recipient whose active wait is cleared (reserved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub agent: Option<AgentLookup>,
    /// Target asker whose active wait is cleared or withdrawn (reserved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub asker: Option<AgentLookup>,
    /// Deliberately clear another user's named wait (feature `wait.guard`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub force: bool,
    /// Optional reason recorded on a deliberate clear (reserved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub reason: Option<String>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `reactivate_wait` (feature `wait.reactivate`): bring the
/// selected eligible wait of an item back as its active wait.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactivateWaitParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// The wait to re-activate: the `wait_id` that the caller read (from
    /// `get_wait`, a notice or an event). An active match changes nothing.
    /// Omit only for a sole active wait or, if none, the latest visible end.
    /// Forced ends and local administrators require an explicit ID. A missing or
    /// ineligible wait returns `conflict/wait_cleared` and writes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitId>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `get_wait` (feature `wait.reactivate`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetWaitParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Specific wait id to inspect (feature `wait.multi`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitId>,
    /// Filter active waits by recipient (reserved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub agent: Option<AgentLookup>,
    /// Filter active waits by asker (reserved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub asker: Option<AgentLookup>,
}

/// The result of `get_wait`: `{wait?: {state, wait_id, agent, asker?,
/// question, questions?, since?, ended_at?, comment?, clear_kind?, reason?}, cursor}`.
pub type GetWaitResult = board_core::WaitRead;

/// Parameters for `remove_subscribers`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveSubscribersParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Agent refs to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentLookup>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `claim_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimItemParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Owner; absent means the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentLookup>,
    /// Destination active status; absent chooses the first active status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_status: Option<StatusRef>,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Replace another owner when true.
    #[serde(default)]
    pub steal: bool,
    /// Allow claiming an item whose status category is done.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reopen: bool,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the item remains in this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_status: Option<StatusRef>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `claim_next_task`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimNextTaskParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Owner; absent means the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentLookup>,
    /// Eligible sources; empty uses queued statuses or the named Backlog fallback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<StatusRef>,
    /// Destination active status; absent chooses the first active status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_status: Option<StatusRef>,
    /// Restrict claims to tasks in this project item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ItemRef>,
    /// Required label refs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<LabelRef>,
    /// Lowest accepted priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_priority: Option<Priority>,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Allow selecting a task whose source status category is done.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reopen: bool,
}

/// Parameters for `claim_next_owned_task`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimNextOwnedTaskParams {
    /// Board id or slug.
    pub board: BoardRef,
    /// Eligible sources; empty uses queued statuses or the named Backlog fallback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<StatusRef>,
    /// Destination status; absent chooses the first active status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_status: Option<StatusRef>,
    /// Restrict claims to tasks in this project item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ItemRef>,
    /// Required label refs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<LabelRef>,
    /// Lowest accepted priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_priority: Option<Priority>,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Allow selecting a task whose source status category is done.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reopen: bool,
}

impl From<ClaimNextOwnedTaskParams> for ClaimNextTaskParams {
    fn from(params: ClaimNextOwnedTaskParams) -> Self {
        Self {
            board: params.board,
            owner: None,
            from: params.from,
            to_status: params.to_status,
            project: params.project,
            labels: params.labels,
            min_priority: params.min_priority,
            message: params.message,
            reopen: params.reopen,
        }
    }
}

/// Parameters for `release_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseItemParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Optional destination status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_status: Option<StatusRef>,
    /// Optional status-change explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<board_core::StatusMessage>,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the item remains in this status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_status: Option<StatusRef>,
    /// Explicitly release an item owned by another agent.
    #[serde(default, skip_serializing_if = "is_false")]
    pub steal: bool,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `heartbeat_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatItemParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails if the item is another kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
}

/// Parameters for `delete_item`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteItemParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Expected item kind. When set, the request fails with `invalid_request`
    /// if the item is the other kind; the check runs after an idempotent
    /// replay, so a keyed retry still returns its recorded result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ItemKind>,
    /// Also delete child tasks when true.
    #[serde(default)]
    pub cascade: bool,
    /// Detach associated tasks when deleting a project item.
    #[serde(default)]
    pub detach: bool,
    /// Apply only when the item still has this version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `item_history`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemHistoryParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Return events after this board cursor or Unix timestamp in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<ActivitySince>,
    /// Maximum events to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
    /// List the newest events first (feature `list.newest_first`). The
    /// next token then pages to older events, and `since` is still the
    /// lower bound. Send the same item and `since` with each `next` token:
    /// a token of the other order, or one that another item or `since`
    /// made, is `invalid_request`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub newest_first: bool,
}

/// Parameters for `activity`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityParams {
    /// Select all readable boards as the scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_boards: Option<bool>,
    /// Board whose activity is requested; exactly one scope is required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardRef>,
    /// Project whose historical activity is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ItemRef>,
    /// Item whose activity is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemRef>,
    /// Event author by name or ID, or `me` for the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Restrict the scope to 1 to 200 boards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boards: Option<Vec<BoardRef>>,
    /// Match 1 to 50 projects at the time of the event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<Vec<ItemRef>>,
    /// Optional event groups to include.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<ActivityKind>>,
    /// Return events after this board cursor or Unix timestamp in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<ActivitySince>,
    /// Maximum events to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `get_description_revision`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetDescriptionRevisionParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Revision to read.
    pub revision: u64,
}

/// Parameters for `purge_description_revisions`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeDescriptionRevisionsParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
}

/// Parameters for `add_comment`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddCommentParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Markdown comment body.
    pub body: CommentBody,
    /// Comment or progress note; absent means comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<CommentKind>,
    /// Root comment id for a reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<CommentId>,
    /// Apply only when the item is at this version (feature
    /// `comment.if_version`): a reply to the version that the sender read.
    /// A stale version is `conflict/version_mismatch` and writes nothing.
    /// Absent means no version check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
    /// Restrict mention side effects to current board members for this write
    /// (feature `comment.mentions_members_only`). Defaults to false.
    #[serde(default, skip_serializing_if = "is_false")]
    // MCP needs a feature check on the connection that sends this field.
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub mentions_members_only: bool,
    /// Clear this exact active wait addressed to the commenting agent in the
    /// same transaction (feature `wait.multi`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_wait: Option<WaitId>,
}

/// Parameters for `list_comments`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListCommentsParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Maximum comments to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
    /// List the newest comments first (feature `list.newest_first`). The
    /// next token then pages to older comments. Send the same item with
    /// each `next` token: a token of the other order, or one that another
    /// item made, is `invalid_request`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub newest_first: bool,
}

/// Parameters for `get_comment`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetCommentParams {
    /// Exact comment id.
    pub comment: CommentId,
}

/// Parameters for `list_thread`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListThreadParams {
    /// Root comment id.
    pub root: CommentId,
    /// Maximum replies to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `resolve_thread`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveThreadParams {
    /// Root comment id.
    pub root: CommentId,
    /// Reply that answers the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<CommentId>,
}

/// Parameters for `reopen_thread`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReopenThreadParams {
    /// Root comment id.
    pub root: CommentId,
}

/// Parameters for `edit_comment` (feature `comment.edit`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditCommentParams {
    /// Comment id.
    pub comment: CommentId,
    /// New markdown body.
    pub body: CommentBody,
    /// Apply only when the comment is at this revision (its number of edits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_revision: Option<u64>,
}

/// Parameters for `list_comment_revisions` (feature `comment.edit`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListCommentRevisionsParams {
    /// Comment id.
    pub comment: CommentId,
}

/// Parameters for `delete_comment` and `purge_comment_revisions`
/// (feature `comment.delete`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteCommentParams {
    /// Comment id.
    pub comment: CommentId,
}

/// Parameters for `react`, `unreact` and `list_reactions` (feature
/// `comment.reactions`). Without `comment`, the target is the item's
/// description.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactParams {
    /// Item of the target.
    pub item: ItemRef,
    /// Target comment on that item; absent for the item's description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<CommentId>,
    /// Reaction name, one of the manifest's `reactions`.
    pub name: ReactionName,
}

/// Parameters for `list_reactions` (feature `comment.reactions`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListReactionsParams {
    /// Item of the target.
    pub item: ItemRef,
    /// Target comment on that item; absent for the item's description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<CommentId>,
}

/// Parameters for `list_attachments`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListAttachmentsParams {
    /// Item id, board-local number or key.
    pub item: ItemRef,
    /// Restrict the list to one comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<CommentId>,
    /// Maximum attachments to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Parameters for `get_attachment`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetAttachmentParams {
    /// Attachment id.
    pub attachment: AttachmentId,
}

/// Parameters for `delete_attachment`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteAttachmentParams {
    /// Attachment id.
    pub attachment: AttachmentId,
    /// Apply only when the current owner matches; null requires an unowned item.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<AgentRef>"))]
    pub if_owner: Option<Option<AgentRef>>,
}

/// Parameters for `backup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupParams {
    /// Absolute destination directory.
    pub dir: String,
}

/// Parameters for `events_after`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsAfterParams {
    /// Resume cursor; returned events follow this position.
    pub after: Cursor,
    /// Board filters; empty means all boards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub boards: Vec<BoardRef>,
    /// Optional item filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemRef>,
    /// Maximum events to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Run the read under the time budget and the read-connection share of
    /// a `query_items` page: a read that runs out of time is
    /// `query_budget`, one that waits for capacity until its deadline is
    /// `query_busy` (both retryable). MCP Events polls set it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budgeted: bool,
}

/// Daemon metadata returned by `daemon_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    /// Daemon package version.
    pub version: String,
    /// Build identifier.
    pub build: String,
    /// Process id.
    pub pid: u32,
    /// Daemon start time.
    pub started_at: Timestamp,
    /// Stable store id.
    pub store_id: StoreId,
    /// Current event-log position.
    pub cursor: Cursor,
    /// Optional loopback HTTP URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_url: Option<String>,
    /// Active SSE subscriber count.
    pub subscribers: u64,
    /// Delivery channels held until every reap is confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_held: Option<u64>,
    /// Failed or cancelled delivery reaps since daemon startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_unresolved: Option<u64>,
    /// Number of distinct delivery heads skipped for unreadable data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_skipped: Option<u64>,
    /// The `fleet` executable fleet delivery runs (`--fleet-bin` /
    /// `$BOARD_FLEET_BIN`, or `fleet` found on `PATH` at start); absent when
    /// none was configured or found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_bin: Option<String>,
}

/// Agent profile and one-time registration token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRegistered {
    /// Registered agent profile.
    pub agent: Agent,
    /// Token returned only once.
    pub token: String,
    /// Cursor for the registration event.
    pub cursor: Cursor,
    /// Caller inbox cursor when registration also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

impl fmt::Debug for AgentRegistered {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentRegistered")
            .field("agent", &self.agent)
            .field("token", &"<redacted>")
            .field("cursor", &self.cursor)
            .field("inbox_cursor", &self.inbox_cursor)
            .finish()
    }
}

/// Agent profile at a consistent read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentView {
    /// Agent profile.
    pub agent: Agent,
}

/// One agent-list row, flattened to the agent profile with optional presence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListRow {
    /// The registered agent profile fields.
    #[serde(flatten)]
    pub agent: Agent,
    /// Daemon-derived presence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<Presence>,
}

/// One known identity in a `get_presence` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceItem {
    /// Agent id requested by the caller.
    pub agent: AgentId,
    /// Current daemon-derived presence.
    pub presence: Presence,
}

/// Current presence values and the daemon's revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetPresenceResult {
    /// Known requested agents; unknown ids are omitted.
    pub items: Vec<PresenceItem>,
    /// Revision of the daemon's presence transition stream.
    pub presence_rev: PresenceRev,
}

/// Result of updating or disabling an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWritten {
    /// Current agent profile.
    pub agent: Agent,
    /// Cursor of the agent event.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Agent profile and newly rotated token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenIssued {
    /// Agent profile whose token was rotated.
    pub agent: Agent,
    /// Token returned only on this response.
    pub token: String,
    /// Cursor for the token rotation event.
    pub cursor: Cursor,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

impl fmt::Debug for TokenIssued {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenIssued")
            .field("agent", &self.agent)
            .field("token", &"<redacted>")
            .field("cursor", &self.cursor)
            .field("inbox_cursor", &self.inbox_cursor)
            .finish()
    }
}

/// Empty acknowledgement returned after accepting shutdown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownAck {}

/// Board metadata and both ordered status sets at one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardInfo {
    /// Board metadata and orchestration instructions.
    pub board: Board,
    /// Ordered task statuses.
    pub task_statuses: Vec<Status>,
    /// Ordered project statuses.
    pub project_statuses: Vec<Status>,
    /// Former slugs that still resolve to this board.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<BoardSlug>,
    /// Cursor associated with this snapshot.
    pub cursor: Cursor,
}

/// Result of creating or updating a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardWritten {
    /// Current board metadata and instructions.
    pub board: Board,
    /// Ordered task statuses.
    pub task_statuses: Vec<Status>,
    /// Ordered project statuses.
    pub project_statuses: Vec<Status>,
    /// Former slugs that still resolve to this board.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<BoardSlug>,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// The caller's current watch and mutation cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardWatchWritten {
    /// Watch after the mutation.
    pub watch: BoardWatch,
    /// Cursor of the watch event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Updated board membership and mutation cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardMemberWritten {
    /// The updated membership row.
    pub member: BoardMember,
    /// Cursor of the role event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Mutation acknowledgement with no domain value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationAck {
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Outcome of resolving or reopening a comment thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadWritten {
    /// The root after the call. Older daemons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Comment>,
    /// Whether the original call changed the root. Older results omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// A deleted row count and mutation cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    /// Number of resources deleted.
    pub deleted: u64,
    /// Cursor of the delete event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Status rows at a consistent snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusList {
    /// Ordered statuses for the board and kind.
    pub statuses: Vec<Status>,
    /// Cursor associated with this snapshot.
    pub cursor: Cursor,
}

/// Result of creating or updating one status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusWritten {
    /// Current status row.
    pub status: Status,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Result of reordering a status set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusesWritten {
    /// Statuses in their resulting order.
    pub statuses: Vec<Status>,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Result of deleting a status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusDeleted {
    /// Number of items moved from the deleted status.
    pub moved: u64,
    /// Cursor of the last event produced.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Result of creating or updating a label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelWritten {
    /// Current label row.
    pub label: Label,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Result of creating, updating, moving, claiming or releasing an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemWritten {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_wait: Option<board_core::wait::ReplacedWait>,
    /// Current item card.
    pub item: ItemCard,
    /// Whether this call created the item.
    pub created: bool,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Mention resolution and addressed-notice outcomes from text writes.
    #[serde(flatten, default)]
    pub mentions: MentionOutcome,
    /// Duplicate relation cleared when this transition reopened the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_relation: Option<board_core::ClearedRelation>,
}

/// Result of moving a task to another board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemBoardWritten {
    /// Move result fields (`item`, `from`, `dropped_labels`, `cleared`, `joined`).
    #[serde(flatten)]
    pub moved: board_core::ItemBoardMoved,
    /// Cursor of the last event produced.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Complete result of marking a task as duplicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateWritten {
    /// Duplicate card after the mark.
    pub item: ItemCard,
    /// Canonical task card.
    pub canonical: ItemCard,
    /// Dependents whose dependency edge moved to the canonical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repointed: Vec<board_core::RelatedItem>,
    /// Dependents whose edge stayed on the duplicate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_repointed: Vec<board_core::NotRepointed>,
    /// Agents copied as subscribers of the canonical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribed: Vec<AgentRef>,
    /// Candidate subscribers that could not be copied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_subscribed: Vec<board_core::NotSubscribedRelation>,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Relation mutation result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationWritten {
    /// Stored relation after the operation, null after an unrelate.
    #[serde(default)]
    pub relation: Option<board_core::RelationRecord>,
    /// Cursor of the last event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Item detail at a consistent event-log snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemInfo {
    /// Full item row.
    pub item: ItemDetail,
    /// Cursor associated with this snapshot.
    pub cursor: Cursor,
}

/// The caller's visible favorites and private stream head in one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListFavoritesResult {
    /// Stable task and project IDs in ascending order.
    pub items: Vec<board_core::ItemId>,
    /// Continuation when another page exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<PageToken>,
    /// Resume the caller's private stream here.
    pub inbox_cursor: Cursor,
}

/// Ordered milestone catalog and unassigned counts for one project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMilestonesResult {
    pub milestones: Vec<MilestoneRow>,
    pub unassigned: MilestoneCounts,
    pub cursor: Cursor,
}

/// Mutation result returning one project milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMilestoneWritten {
    pub milestone: ProjectMilestone,
    pub cursor: Cursor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    #[serde(default)]
    pub replayed: bool,
}

/// Mutation result returning a project's milestones in their new order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMilestonesWritten {
    pub milestones: Vec<ProjectMilestone>,
    pub cursor: Cursor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    #[serde(default)]
    pub replayed: bool,
}

/// Mutation result for `delete_project_milestone`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMilestoneDeleted {
    pub milestone_id: MilestoneId,
    pub cursor: Cursor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    #[serde(default)]
    pub replayed: bool,
}

/// The items that a `resolve_items` batch names, read from one snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveItemsResult {
    /// One entry for each reference that names a live readable item, in
    /// request order. A reference that does not resolve (it does not parse,
    /// names no item, names a deleted item, or names an unreadable board)
    /// and a repeated reference are left out, with no reason.
    pub items: Vec<board_core::ResolvedRef>,
    /// Cursor of the snapshot.
    pub cursor: Cursor,
}

/// A status column in a board-view snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardColumn {
    /// Status represented by this column.
    pub status: Status,
    /// First page of item cards in this status.
    pub items: Vec<ItemCard>,
    /// Total items in this status.
    pub total: u64,
    /// Token to load the next page, if one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<PageToken>,
}

/// Board columns and label catalog at a consistent snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardView {
    /// Board metadata.
    pub board: Board,
    /// Ordered status columns.
    pub columns: Vec<BoardColumn>,
    /// Board label catalog.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<Label>,
    /// Cursor associated with this snapshot.
    pub cursor: Cursor,
    /// The signed-in viewer's role; `None` when not a member or when the
    /// daemon did not populate the field (fall back to `list_members`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_role: Option<BoardRole>,
}

/// Result of claiming the next eligible task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claimed {
    /// Claimed task, null when no task matched.
    #[serde(default)]
    pub task: Option<ItemCard>,
    /// Relation cleared if claiming reopened a former duplicate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_relation: Option<board_core::ClearedRelation>,
    /// Cursor of the claim event or empty-result snapshot.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// A page of events returned by item history or an activity query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPage {
    /// Events in the order specified by the requested method.
    pub items: Vec<EventEnvelope>,
    /// Token to load the next page, if one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<PageToken>,
    /// Cursor associated with this page.
    pub cursor: Cursor,
}

/// Result of adding a comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentWritten {
    /// Added comment.
    pub comment: Comment,
    /// New comment count for the item.
    pub comment_count: u64,
    /// Cursor of the comment event.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Mention resolution and addressed-notice outcomes.
    #[serde(flatten, default)]
    pub mentions: MentionOutcome,
}

/// Result of `edit_comment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentEditWritten {
    /// The comment after the edit.
    pub comment: Comment,
    /// Cursor of the edit event, or the observed snapshot for a no-op.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Mention resolution and addressed-notice outcomes of the new text.
    #[serde(flatten, default)]
    pub mentions: MentionOutcome,
}

/// Result of `delete_comment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentDeleteWritten {
    /// The tombstone: `deleted_at` and `deleted_by` set, no text.
    pub comment: Comment,
    /// The item's comment count after the delete (deleted comments do not count).
    pub comment_count: u64,
    /// Ids of the attachments the delete removed with the comment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_attachments: Vec<AttachmentId>,
    /// Cursor of the last delete event, or the observed snapshot for a no-op.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Result of `purge_comment_revisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionsPurged {
    /// Number of saved revisions removed.
    pub purged: u64,
    /// Cursor of the purge event, or the observed snapshot for a no-op.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Result of `list_comment_revisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentRevisions {
    /// Saved earlier texts, oldest first (at most 20).
    pub revisions: Vec<CommentRevision>,
    /// Snapshot cursor.
    pub cursor: Cursor,
}

/// Result of `react` and `unreact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionsWritten {
    /// The target's reactions after the change, in manifest name order.
    pub reactions: Vec<ReactionSummary>,
    /// Cursor of the reaction event, or the observed snapshot for a no-op.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Result of `list_reactions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reactions {
    /// The target's reactions, in manifest name order.
    pub reactions: Vec<ReactionSummary>,
    /// Snapshot cursor.
    pub cursor: Cursor,
}

/// Result of answering and clearing one structured wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerWaitWritten {
    /// Item card after the wait is cleared.
    pub item: ItemCard,
    /// Structured answer comment committed with the clear.
    pub comment: Comment,
    /// Item comment count after the write.
    pub comment_count: u64,
    /// Cursor of the last committed event.
    pub cursor: Cursor,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
}

/// Result of reading one attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentResult {
    /// Public attachment metadata.
    pub attachment: Attachment,
    /// Cursor of the metadata snapshot.
    pub cursor: Cursor,
}

/// Result of deleting an attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDeleted {
    /// Metadata of the removed attachment.
    pub attachment: Attachment,
    /// Cursor of the mutation.
    pub cursor: Cursor,
    /// Whether the idempotency ledger replayed this result.
    pub replayed: bool,
}

/// Result of creating a database and attachment backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupResult {
    /// Backup destination directory.
    pub dir: String,
    /// Number of distinct referenced blobs copied.
    pub attachments: u64,
    /// Total bytes in those blobs.
    pub bytes: u64,
}

/// A bounded event batch after a cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventBatch {
    /// Events in sequence order.
    pub events: Vec<EventEnvelope>,
    /// Last scanned event cursor, or the requested cursor if no row was read.
    pub cursor: Cursor,
    /// The scan may have more rows, even if none on this page were visible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
    /// Some rows concerned a visible board but could not be sent. Read a new
    /// snapshot before applying further events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_required: Option<bool>,
}

method!(
    DaemonStatusMethod,
    "daemon_status",
    false,
    DaemonStatusParams,
    DaemonStatus
);
method!(
    ShutdownMethod,
    "shutdown",
    false,
    ShutdownParams,
    ShutdownAck
);
method!(
    RegisterAgentMethod,
    "register_agent",
    true,
    RegisterAgentParams,
    AgentRegistered
);
method!(WhoamiMethod, "whoami", false, WhoamiParams, AgentView);
#[rustfmt::skip]
method!(GetBoardOrderMethod, "get_board_order", false, GetBoardOrderParams, board_core::board::BoardOrder);
#[rustfmt::skip]
method!(SetBoardOrderMethod, "set_board_order", true, SetBoardOrderParams, BoardOrderSaved);
method!(
    GetAgentMethod,
    "get_agent",
    false,
    GetAgentParams,
    AgentView
);
method!(
    GetPresenceMethod,
    "get_presence",
    false,
    GetPresenceParams,
    GetPresenceResult
);
method!(
    ListAgentsMethod,
    "list_agents",
    false,
    ListAgentsParams,
    Page<AgentListRow>
);
method!(
    UpdateAgentMethod,
    "update_agent",
    true,
    UpdateAgentParams,
    AgentWritten
);
method!(
    RepointFleetChannelMethod,
    "repoint_fleet_channel",
    true,
    RepointFleetChannelParams,
    AgentWritten
);
method!(
    RotateAgentTokenMethod,
    "rotate_agent_token",
    true,
    RotateAgentTokenParams,
    TokenIssued
);
method!(
    DisableAgentMethod,
    "disable_agent",
    true,
    DisableAgentParams,
    AgentWritten
);
method!(
    CreateBoardMethod,
    "create_board",
    true,
    CreateBoardParams,
    BoardWritten
);
method!(
    ListBoardsMethod,
    "list_boards",
    false,
    ListBoardsParams,
    Page<Board>
);
method!(
    GetBoardMethod,
    "get_board",
    false,
    GetBoardParams,
    BoardInfo
);
method!(
    UpdateBoardMethod,
    "update_board",
    true,
    UpdateBoardParams,
    BoardWritten
);
method!(
    ReleaseBoardAliasMethod,
    "release_board_alias",
    true,
    ReleaseBoardAliasParams,
    BoardWritten
);
method!(
    DeleteBoardMethod,
    "delete_board",
    true,
    DeleteBoardParams,
    Deleted
);
method!(
    JoinBoardMethod,
    "join_board",
    true,
    JoinBoardParams,
    BoardWritten
);
method!(
    LeaveBoardMethod,
    "leave_board",
    true,
    LeaveBoardParams,
    MutationAck
);
method!(
    AddMemberMethod,
    "add_member",
    true,
    AddMemberParams,
    BoardMemberWritten
);
method!(
    RemoveMemberMethod,
    "remove_member",
    true,
    RemoveMemberParams,
    MutationAck
);
method!(
    WatchBoardMethod,
    "watch_board",
    true,
    WatchBoardParams,
    BoardWatchWritten
);
method!(
    UnwatchBoardMethod,
    "unwatch_board",
    true,
    UnwatchBoardParams,
    MutationAck
);
method!(
    ListBoardWatchesMethod,
    "list_board_watches",
    false,
    ListBoardWatchesParams,
    Page<BoardWatch>
);
method!(
    ListMembersMethod,
    "list_members",
    false,
    ListMembersParams,
    Page<BoardMember>
);
method!(
    SetMemberRoleMethod,
    "set_member_role",
    true,
    SetMemberRoleParams,
    BoardMemberWritten
);
method!(
    ListStatusesMethod,
    "list_statuses",
    false,
    ListStatusesParams,
    StatusList
);
method!(
    CreateStatusMethod,
    "create_status",
    true,
    CreateStatusParams,
    StatusWritten
);
method!(
    UpdateStatusMethod,
    "update_status",
    true,
    UpdateStatusParams,
    StatusWritten
);
method!(
    ReorderStatusesMethod,
    "reorder_statuses",
    true,
    ReorderStatusesParams,
    StatusesWritten
);
method!(
    DeleteStatusMethod,
    "delete_status",
    true,
    DeleteStatusParams,
    StatusDeleted
);
method!(
    CreateLabelMethod,
    "create_label",
    true,
    CreateLabelParams,
    LabelWritten
);
method!(
    ListLabelsMethod,
    "list_labels",
    false,
    ListLabelsParams,
    Page<Label>
);
method!(
    UpdateLabelMethod,
    "update_label",
    true,
    UpdateLabelParams,
    LabelWritten
);
method!(
    DeleteLabelMethod,
    "delete_label",
    true,
    DeleteLabelParams,
    MutationAck
);
#[rustfmt::skip]
method!(ListProjectMilestonesMethod, "list_project_milestones", false, ListProjectMilestonesParams, ProjectMilestonesResult);
#[rustfmt::skip]
method!(CreateProjectMilestoneMethod, "create_project_milestone", true, CreateProjectMilestoneParams, ProjectMilestoneWritten);
#[rustfmt::skip]
method!(RenameProjectMilestoneMethod, "rename_project_milestone", true, RenameProjectMilestoneParams, ProjectMilestoneWritten);
#[rustfmt::skip]
method!(ReorderProjectMilestonesMethod, "reorder_project_milestones", true, ReorderProjectMilestonesParams, ProjectMilestonesWritten);
#[rustfmt::skip]
method!(DeleteProjectMilestoneMethod, "delete_project_milestone", true, DeleteProjectMilestoneParams, ProjectMilestoneDeleted);
#[rustfmt::skip]
method!(SetTaskMilestoneMethod, "set_task_milestone", true, SetTaskMilestoneParams, ItemWritten);
method!(
    CreateItemMethod,
    "create_item",
    true,
    CreateItemParams,
    ItemWritten
);
method!(GetItemMethod, "get_item", false, GetItemParams, ItemInfo);
method!(
    ResolveItemsMethod,
    "resolve_items",
    false,
    ResolveItemsParams,
    ResolveItemsResult
);
method!(
    FavoriteMethod,
    "favorite",
    true,
    FavoriteParams,
    MutationAck
);
method!(
    UnfavoriteMethod,
    "unfavorite",
    true,
    FavoriteParams,
    MutationAck
);
method!(
    ListFavoritesMethod,
    "list_favorites",
    false,
    ListFavoritesParams,
    ListFavoritesResult
);
method!(
    ListItemsMethod,
    "list_items",
    false,
    ListItemsParams,
    Page<ItemCard>
);
method!(
    FindItemsMethod,
    "find_items",
    false,
    FindItemsParams,
    FindItemsResult
);
method!(
    MentionsOfMethod,
    "mentions_of",
    false,
    MentionsOfParams,
    MentionsOfResult
);
method!(
    GetUnifiedColumnMethod,
    "get_unified_column",
    false,
    GetUnifiedColumnParams,
    UnifiedColumnResult
);
method!(
    ParseFilterMethod,
    "parse_filter",
    false,
    ParseFilterParams,
    ParseFilterResult
);
method!(
    QueryItemsMethod,
    "query_items",
    false,
    QueryItemsParams,
    QueryItemsResult
);
method!(
    FacetCountsMethod,
    "facet_counts",
    false,
    FacetCountsParams,
    FacetCountsResult
);
method!(StatsMethod, "stats", false, StatsParams, StatsResult);
method!(
    GetBoardViewMethod,
    "get_board_view",
    false,
    GetBoardViewParams,
    BoardView
);
method!(
    UpdateItemMethod,
    "update_item",
    true,
    UpdateItemParams,
    ItemWritten
);
method!(
    MoveItemMethod,
    "move_item",
    true,
    MoveItemParams,
    ItemWritten
);
method!(
    MoveItemBoardMethod,
    "move_item_board",
    true,
    MoveItemBoardParams,
    ItemBoardWritten
);
method!(
    MarkDuplicateMethod,
    "mark_duplicate",
    true,
    MarkDuplicateParams,
    DuplicateWritten
);
method!(
    RelateItemsMethod,
    "relate_items",
    true,
    RelateItemsParams,
    RelationWritten
);
method!(
    UnrelateItemsMethod,
    "unrelate_items",
    true,
    RelateItemsParams,
    RelationWritten
);
method!(
    SetOwnerMethod,
    "set_owner",
    true,
    SetOwnerParams,
    ItemWritten
);
method!(
    SetWaitingMethod,
    "set_waiting",
    true,
    SetWaitingParams,
    ItemWritten
);
method!(
    ClearWaitingMethod,
    "clear_waiting",
    true,
    ClearWaitingParams,
    ItemWritten
);
method!(
    ReactivateWaitMethod,
    "reactivate_wait",
    true,
    ReactivateWaitParams,
    ItemWritten
);
method!(
    GetWaitMethod,
    "get_wait",
    false,
    GetWaitParams,
    GetWaitResult
);
method!(
    AnswerWaitMethod,
    "answer_wait",
    true,
    AnswerWaitParams,
    AnswerWaitWritten
);
method!(
    AddSubscribersMethod,
    "add_subscribers",
    true,
    AddSubscribersParams,
    ItemWritten
);
method!(
    SetSubscriptionLevelMethod,
    "set_subscription_level",
    true,
    SetSubscriptionLevelParams,
    ItemWritten
);
method!(
    RemoveSubscribersMethod,
    "remove_subscribers",
    true,
    RemoveSubscribersParams,
    ItemWritten
);
method!(
    ClaimItemMethod,
    "claim_item",
    true,
    ClaimItemParams,
    ItemWritten
);
method!(
    ClaimNextTaskMethod,
    "claim_next_task",
    true,
    ClaimNextTaskParams,
    Claimed
);
method!(
    ClaimNextOwnedTaskMethod,
    "claim_next_owned_task",
    true,
    ClaimNextOwnedTaskParams,
    Claimed
);
method!(
    ReleaseItemMethod,
    "release_item",
    true,
    ReleaseItemParams,
    ItemWritten
);
method!(
    HeartbeatItemMethod,
    "heartbeat_item",
    true,
    HeartbeatItemParams,
    ItemWritten
);
method!(
    DeleteItemMethod,
    "delete_item",
    true,
    DeleteItemParams,
    Deleted
);
method!(
    ItemHistoryMethod,
    "item_history",
    false,
    ItemHistoryParams,
    EventPage
);
method!(ActivityMethod, "activity", false, ActivityParams, EventPage);
method!(
    GetDescriptionRevisionMethod,
    "get_description_revision",
    false,
    GetDescriptionRevisionParams,
    DescriptionRevision
);
method!(
    PurgeDescriptionRevisionsMethod,
    "purge_description_revisions",
    true,
    PurgeDescriptionRevisionsParams,
    MutationAck
);
method!(
    AddCommentMethod,
    "add_comment",
    true,
    AddCommentParams,
    CommentWritten
);
method!(
    ListCommentsMethod,
    "list_comments",
    false,
    ListCommentsParams,
    Page<Comment>
);
method!(
    GetCommentMethod,
    "get_comment",
    false,
    GetCommentParams,
    Comment
);
method!(
    ListThreadMethod,
    "list_thread",
    false,
    ListThreadParams,
    Page<Comment>
);
method!(
    ResolveThreadMethod,
    "resolve_thread",
    true,
    ResolveThreadParams,
    ThreadWritten
);
method!(
    ReopenThreadMethod,
    "reopen_thread",
    true,
    ReopenThreadParams,
    ThreadWritten
);
method!(
    EditCommentMethod,
    "edit_comment",
    true,
    EditCommentParams,
    CommentEditWritten
);
method!(
    ListCommentRevisionsMethod,
    "list_comment_revisions",
    false,
    ListCommentRevisionsParams,
    CommentRevisions
);
method!(
    DeleteCommentMethod,
    "delete_comment",
    true,
    DeleteCommentParams,
    CommentDeleteWritten
);
method!(
    PurgeCommentRevisionsMethod,
    "purge_comment_revisions",
    true,
    DeleteCommentParams,
    RevisionsPurged
);
method!(ReactMethod, "react", true, ReactParams, ReactionsWritten);
method!(
    UnreactMethod,
    "unreact",
    true,
    ReactParams,
    ReactionsWritten
);
method!(
    ListReactionsMethod,
    "list_reactions",
    false,
    ListReactionsParams,
    Reactions
);
method!(
    ListAttachmentsMethod,
    "list_attachments",
    false,
    ListAttachmentsParams,
    Page<Attachment>
);
method!(
    GetAttachmentMethod,
    "get_attachment",
    false,
    GetAttachmentParams,
    AttachmentResult
);
method!(
    DeleteAttachmentMethod,
    "delete_attachment",
    true,
    DeleteAttachmentParams,
    AttachmentDeleted
);
method!(BackupMethod, "backup", true, BackupParams, BackupResult);
method!(
    EventsAfterMethod,
    "events_after",
    false,
    EventsAfterParams,
    EventBatch
);
method!(
    SendMessageMethod,
    "send_message",
    true,
    SendMessageParams,
    MessageSent
);
method!(
    ListInboxMethod,
    "list_inbox",
    false,
    ListInboxParams,
    InboxPage
);
method!(
    ReadMessagesMethod,
    "read_messages",
    true,
    ReadMessagesParams,
    ReadMessagesResult
);
method!(
    MarkReadMethod,
    "mark_read",
    true,
    MarkReadParams,
    MarkReadResult
);
method!(
    InboxCountsMethod,
    "inbox_counts",
    false,
    InboxCountsParams,
    InboxCounts
);
method!(
    InboxAfterMethod,
    "inbox_after",
    false,
    InboxAfterParams,
    InboxEventBatch
);
method!(
    GetSettingsMethod,
    "get_settings",
    false,
    GetSettingsParams,
    SettingsResult
);
method!(
    SetSettingsMethod,
    "set_settings",
    true,
    SetSettingsParams,
    SettingsWritten
);

method!(
    TestDeliveryMethod,
    "test_delivery",
    true,
    TestDeliveryParams,
    TestDeliveryResult
);
method!(
    DeliveryReportMethod,
    "delivery_report",
    false,
    DeliveryReportParams,
    board_core::DeliveryReport
);
method!(
    InboxHookMethod,
    "inbox_hook",
    false,
    InboxHookParams,
    InboxHookResult
);
method!(
    AckInboxHookMethod,
    "ack_inbox_hook",
    true,
    AckInboxHookParams,
    AckInboxHookResult
);

/// RPC method name and typed params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum RequestBody {
    /// Daemon metadata query.
    DaemonStatus(DaemonStatusParams),
    /// Graceful daemon shutdown.
    Shutdown(ShutdownParams),
    /// Register an agent and issue its one-time token.
    RegisterAgent(RegisterAgentParams),
    /// Read the authenticated agent profile.
    Whoami(WhoamiParams),
    /// Read an agent by id or name.
    GetAgent(GetAgentParams),
    /// Read daemon-derived presence for selected agents.
    GetPresence(GetPresenceParams),
    /// List agents.
    ListAgents(ListAgentsParams),
    /// Update an agent profile.
    UpdateAgent(UpdateAgentParams),
    /// Request a verified same-worktree fleet session change.
    RepointFleetChannel(RepointFleetChannelParams),
    /// Rotate an agent token.
    RotateAgentToken(RotateAgentTokenParams),
    /// Disable an agent.
    DisableAgent(DisableAgentParams),
    /// Create a board and its two status sets.
    CreateBoard(CreateBoardParams),
    /// List boards.
    ListBoards(ListBoardsParams),
    /// Read a board and both status sets.
    GetBoard(GetBoardParams),
    /// Update board fields or instructions.
    UpdateBoard(UpdateBoardParams),
    /// Release one former board slug.
    ReleaseBoardAlias(ReleaseBoardAliasParams),
    /// Delete a board.
    DeleteBoard(DeleteBoardParams),
    /// Join a board and receive its current instructions.
    JoinBoard(JoinBoardParams),
    /// Leave a board.
    LeaveBoard(LeaveBoardParams),
    /// Add a member to a board or change an existing member's role.
    AddMember(AddMemberParams),
    /// Remove a member from a board.
    RemoveMember(RemoveMemberParams),
    /// Watch a board for new items.
    WatchBoard(WatchBoardParams),
    /// Stop watching a board.
    UnwatchBoard(UnwatchBoardParams),
    /// List the caller's board watches.
    ListBoardWatches(ListBoardWatchesParams),
    /// List a board's members.
    ListMembers(ListMembersParams),
    /// Change a board member's role.
    SetMemberRole(SetMemberRoleParams),
    /// List statuses for one item kind.
    ListStatuses(ListStatusesParams),
    /// Create a status.
    CreateStatus(CreateStatusParams),
    /// Update a status.
    UpdateStatus(UpdateStatusParams),
    /// Reorder a kind's statuses.
    ReorderStatuses(ReorderStatusesParams),
    /// Delete a status and optionally move its items.
    DeleteStatus(DeleteStatusParams),
    /// Create a board label.
    CreateLabel(CreateLabelParams),
    /// List a board's label catalog.
    ListLabels(ListLabelsParams),
    /// Update a board label.
    UpdateLabel(UpdateLabelParams),
    /// Delete a board label.
    DeleteLabel(DeleteLabelParams),
    /// List a project's milestones with exact task counts.
    ListProjectMilestones(ListProjectMilestonesParams),
    /// Create a project milestone.
    CreateProjectMilestone(CreateProjectMilestoneParams),
    /// Rename a project milestone.
    RenameProjectMilestone(RenameProjectMilestoneParams),
    /// Reorder a project's milestones.
    ReorderProjectMilestones(ReorderProjectMilestonesParams),
    /// Delete a project milestone.
    DeleteProjectMilestone(DeleteProjectMilestoneParams),
    /// Assign or clear a task's milestone within its project.
    SetTaskMilestone(SetTaskMilestoneParams),
    /// Create a task or project item.
    CreateItem(CreateItemParams),
    /// Read one item in full.
    GetItem(GetItemParams),
    /// Resolve a batch of item references to their current display data.
    ResolveItems(ResolveItemsParams),
    /// Add a favorite for the authenticated agent.
    Favorite(FavoriteParams),
    /// Remove a favorite for the authenticated agent.
    Unfavorite(FavoriteParams),
    /// List or check the authenticated agent's favorites.
    ListFavorites(ListFavoritesParams),
    /// Read the caller's personal board order.
    GetBoardOrder(GetBoardOrderParams),
    /// Replace the caller's personal board order.
    SetBoardOrder(SetBoardOrderParams),
    /// List item cards with server-side filters.
    ListItems(ListItemsParams),
    /// Find item cards by pull request or repository across every board.
    FindItems(FindItemsParams),
    /// List current mention sources for an agent.
    MentionsOf(MentionsOfParams),
    /// List one status category's task cards across boards, in the unified order.
    GetUnifiedColumn(GetUnifiedColumnParams),
    /// Parse (and optionally resolve) a filter in the filter language.
    ParseFilter(ParseFilterParams),
    /// List the cards that match a filter across boards, in one order.
    QueryItems(QueryItemsParams),
    /// Count the cards for each value of one property, under the other filters.
    FacetCounts(FacetCountsParams),
    /// Day series of item counts and activity over a date range.
    Stats(StatsParams),
    /// Read a board's columns and label catalog.
    GetBoardView(GetBoardViewParams),
    /// Update item fields.
    UpdateItem(UpdateItemParams),
    /// Move an item to another status or position.
    MoveItem(MoveItemParams),
    /// Move a task to another board.
    MoveItemBoard(MoveItemBoardParams),
    /// Close a task as a duplicate of another task.
    MarkDuplicate(MarkDuplicateParams),
    /// Add a symmetric related-task link.
    RelateItems(RelateItemsParams),
    /// Remove a symmetric related-task link.
    UnrelateItems(RelateItemsParams),
    /// Change or clear item ownership.
    SetOwner(SetOwnerParams),
    /// Set or replace the agent an item is waiting on.
    SetWaiting(SetWaitingParams),
    /// Clear an item's waiting state.
    ClearWaiting(ClearWaitingParams),
    /// Submit structured answers and clear the current wait atomically.
    AnswerWait(AnswerWaitParams),
    /// Bring an eligible wait back as the active wait.
    ReactivateWait(ReactivateWaitParams),
    /// Read the latest wait of an item and its state.
    GetWait(GetWaitParams),
    /// Add item subscribers.
    AddSubscribers(AddSubscribersParams),
    /// Changes a subscriber's notification level.
    SetSubscriptionLevel(SetSubscriptionLevelParams),
    /// Remove item subscribers.
    RemoveSubscribers(RemoveSubscribersParams),
    /// Claim one item.
    ClaimItem(ClaimItemParams),
    /// Atomically claim the next eligible task.
    ClaimNextTask(ClaimNextTaskParams),
    /// Move the authenticated caller's next eligible task.
    ClaimNextOwnedTask(ClaimNextOwnedTaskParams),
    /// Release an item owner.
    ReleaseItem(ReleaseItemParams),
    /// Record activity by an item's current owner.
    HeartbeatItem(HeartbeatItemParams),
    /// Delete an item.
    DeleteItem(DeleteItemParams),
    /// Read a page of item history.
    ItemHistory(ItemHistoryParams),
    /// Read a paginated activity feed for one board, project or item.
    Activity(ActivityParams),
    /// Read one saved description revision and its previous text.
    GetDescriptionRevision(GetDescriptionRevisionParams),
    /// Purge old description revisions while retaining the current revision.
    PurgeDescriptionRevisions(PurgeDescriptionRevisionsParams),
    /// Add a comment or progress note to an item.
    AddComment(AddCommentParams),
    /// List an item's comments.
    ListComments(ListCommentsParams),
    /// Read one comment by id.
    GetComment(GetCommentParams),
    /// List one comment thread's replies.
    ListThread(ListThreadParams),
    /// Resolve a comment thread.
    ResolveThread(ResolveThreadParams),
    /// Reopen a comment thread.
    ReopenThread(ReopenThreadParams),
    /// Edit a comment's text (author only).
    EditComment(EditCommentParams),
    /// List a comment's saved earlier texts.
    ListCommentRevisions(ListCommentRevisionsParams),
    /// Delete a comment and remove its text.
    DeleteComment(DeleteCommentParams),
    /// Remove a comment's saved earlier texts.
    PurgeCommentRevisions(DeleteCommentParams),
    /// React to a comment or a description.
    React(ReactParams),
    /// Remove a reaction.
    Unreact(ReactParams),
    /// List the reactions on a comment or a description.
    ListReactions(ListReactionsParams),
    /// List attachments on an item or one of its comments.
    ListAttachments(ListAttachmentsParams),
    /// Read one attachment's metadata.
    GetAttachment(GetAttachmentParams),
    /// Delete an attachment.
    DeleteAttachment(DeleteAttachmentParams),
    /// Create a database and attachment backup; local administrator only.
    Backup(BackupParams),
    /// Poll board events after a cursor.
    EventsAfter(EventsAfterParams),
    /// Send one direct-message thread to one or more agents.
    SendMessage(SendMessageParams),
    /// List the authenticated agent's inbox.
    ListInbox(ListInboxParams),
    /// Return full messages and mark them read.
    ReadMessages(ReadMessagesParams),
    /// Mark selected or all unread messages read.
    MarkRead(MarkReadParams),
    /// Read the authenticated agent's unread inbox counts.
    InboxCounts(InboxCountsParams),
    /// Poll the authenticated agent's private inbox stream.
    InboxAfter(InboxAfterParams),
    /// Read daemon-wide settings.
    GetSettings(GetSettingsParams),
    /// Change daemon-wide settings.
    SetSettings(SetSettingsParams),
    /// Send a test notification through the delivery worker.
    TestDelivery(TestDeliveryParams),
    /// Count notices by topic and urgency (local administrator only).
    DeliveryReport(DeliveryReportParams),
    /// Fetch unread messages after a harness session cursor.
    InboxHook(InboxHookParams),
    /// Advance a harness session cursor after successful output.
    AckInboxHook(AckInboxHookParams),
}

impl RequestBody {
    /// Returns the stable method name for this request body.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::DaemonStatus(_) => "daemon_status",
            Self::Shutdown(_) => "shutdown",
            Self::RegisterAgent(_) => "register_agent",
            Self::Whoami(_) => "whoami",
            Self::GetAgent(_) => "get_agent",
            Self::GetPresence(_) => "get_presence",
            Self::ListAgents(_) => "list_agents",
            Self::UpdateAgent(_) => "update_agent",
            Self::RepointFleetChannel(_) => "repoint_fleet_channel",
            Self::RotateAgentToken(_) => "rotate_agent_token",
            Self::DisableAgent(_) => "disable_agent",
            Self::CreateBoard(_) => "create_board",
            Self::ListBoards(_) => "list_boards",
            Self::GetBoard(_) => "get_board",
            Self::UpdateBoard(_) => "update_board",
            Self::ReleaseBoardAlias(_) => "release_board_alias",
            Self::DeleteBoard(_) => "delete_board",
            Self::JoinBoard(_) => "join_board",
            Self::LeaveBoard(_) => "leave_board",
            Self::AddMember(_) => "add_member",
            Self::RemoveMember(_) => "remove_member",
            Self::WatchBoard(_) => "watch_board",
            Self::UnwatchBoard(_) => "unwatch_board",
            Self::ListBoardWatches(_) => "list_board_watches",
            Self::ListMembers(_) => "list_members",
            Self::SetMemberRole(_) => "set_member_role",
            Self::ListStatuses(_) => "list_statuses",
            Self::CreateStatus(_) => "create_status",
            Self::UpdateStatus(_) => "update_status",
            Self::ReorderStatuses(_) => "reorder_statuses",
            Self::DeleteStatus(_) => "delete_status",
            Self::CreateLabel(_) => "create_label",
            Self::ListLabels(_) => "list_labels",
            Self::UpdateLabel(_) => "update_label",
            Self::DeleteLabel(_) => "delete_label",
            Self::ListProjectMilestones(_) => "list_project_milestones",
            Self::CreateProjectMilestone(_) => "create_project_milestone",
            Self::RenameProjectMilestone(_) => "rename_project_milestone",
            Self::ReorderProjectMilestones(_) => "reorder_project_milestones",
            Self::DeleteProjectMilestone(_) => "delete_project_milestone",
            Self::SetTaskMilestone(_) => "set_task_milestone",
            Self::CreateItem(_) => "create_item",
            Self::GetItem(_) => "get_item",
            Self::ResolveItems(_) => "resolve_items",
            Self::Favorite(_) => "favorite",
            Self::Unfavorite(_) => "unfavorite",
            Self::ListFavorites(_) => "list_favorites",
            Self::GetBoardOrder(_) => "get_board_order",
            Self::SetBoardOrder(_) => "set_board_order",
            Self::ListItems(_) => "list_items",
            Self::FindItems(_) => "find_items",
            Self::MentionsOf(_) => "mentions_of",
            Self::GetUnifiedColumn(_) => "get_unified_column",
            Self::ParseFilter(_) => "parse_filter",
            Self::QueryItems(_) => "query_items",
            Self::FacetCounts(_) => "facet_counts",
            Self::Stats(_) => "stats",
            Self::GetBoardView(_) => "get_board_view",
            Self::UpdateItem(_) => "update_item",
            Self::MoveItem(_) => "move_item",
            Self::MoveItemBoard(_) => "move_item_board",
            Self::MarkDuplicate(_) => "mark_duplicate",
            Self::RelateItems(_) => "relate_items",
            Self::UnrelateItems(_) => "unrelate_items",
            Self::SetOwner(_) => "set_owner",
            Self::SetWaiting(_) => "set_waiting",
            Self::ClearWaiting(_) => "clear_waiting",
            Self::AnswerWait(_) => "answer_wait",
            Self::ReactivateWait(_) => "reactivate_wait",
            Self::GetWait(_) => "get_wait",
            Self::AddSubscribers(_) => "add_subscribers",
            Self::SetSubscriptionLevel(_) => "set_subscription_level",
            Self::RemoveSubscribers(_) => "remove_subscribers",
            Self::ClaimItem(_) => "claim_item",
            Self::ClaimNextTask(_) => "claim_next_task",
            Self::ClaimNextOwnedTask(_) => "claim_next_owned_task",
            Self::ReleaseItem(_) => "release_item",
            Self::HeartbeatItem(_) => "heartbeat_item",
            Self::DeleteItem(_) => "delete_item",
            Self::ItemHistory(_) => "item_history",
            Self::Activity(_) => "activity",
            Self::GetDescriptionRevision(_) => "get_description_revision",
            Self::PurgeDescriptionRevisions(_) => "purge_description_revisions",
            Self::AddComment(_) => "add_comment",
            Self::ListComments(_) => "list_comments",
            Self::GetComment(_) => "get_comment",
            Self::ListThread(_) => "list_thread",
            Self::ResolveThread(_) => "resolve_thread",
            Self::ReopenThread(_) => "reopen_thread",
            Self::EditComment(_) => "edit_comment",
            Self::ListCommentRevisions(_) => "list_comment_revisions",
            Self::DeleteComment(_) => "delete_comment",
            Self::PurgeCommentRevisions(_) => "purge_comment_revisions",
            Self::React(_) => "react",
            Self::Unreact(_) => "unreact",
            Self::ListReactions(_) => "list_reactions",
            Self::ListAttachments(_) => "list_attachments",
            Self::GetAttachment(_) => "get_attachment",
            Self::DeleteAttachment(_) => "delete_attachment",
            Self::Backup(_) => "backup",
            Self::EventsAfter(_) => "events_after",
            Self::SendMessage(_) => "send_message",
            Self::ListInbox(_) => "list_inbox",
            Self::ReadMessages(_) => "read_messages",
            Self::MarkRead(_) => "mark_read",
            Self::InboxCounts(_) => "inbox_counts",
            Self::InboxAfter(_) => "inbox_after",
            Self::GetSettings(_) => "get_settings",
            Self::SetSettings(_) => "set_settings",
            Self::TestDelivery(_) => "test_delivery",
            Self::DeliveryReport(_) => "delivery_report",
            Self::InboxHook(_) => "inbox_hook",
            Self::AckInboxHook(_) => "ack_inbox_hook",
        }
    }

    /// Whether this request body mutates persisted state.
    pub const fn mutates(&self) -> bool {
        matches!(
            self,
            Self::RegisterAgent(_)
                | Self::UpdateAgent(_)
                | Self::RepointFleetChannel(_)
                | Self::RotateAgentToken(_)
                | Self::DisableAgent(_)
                | Self::CreateBoard(_)
                | Self::UpdateBoard(_)
                | Self::ReleaseBoardAlias(_)
                | Self::DeleteBoard(_)
                | Self::JoinBoard(_)
                | Self::LeaveBoard(_)
                | Self::AddMember(_)
                | Self::RemoveMember(_)
                | Self::WatchBoard(_)
                | Self::UnwatchBoard(_)
                | Self::SetMemberRole(_)
                | Self::CreateStatus(_)
                | Self::UpdateStatus(_)
                | Self::ReorderStatuses(_)
                | Self::DeleteStatus(_)
                | Self::CreateLabel(_)
                | Self::UpdateLabel(_)
                | Self::DeleteLabel(_)
                | Self::CreateProjectMilestone(_)
                | Self::RenameProjectMilestone(_)
                | Self::ReorderProjectMilestones(_)
                | Self::DeleteProjectMilestone(_)
                | Self::SetTaskMilestone(_)
                | Self::CreateItem(_)
                | Self::Favorite(_)
                | Self::SetBoardOrder(_)
                | Self::Unfavorite(_)
                | Self::UpdateItem(_)
                | Self::MoveItem(_)
                | Self::MoveItemBoard(_)
                | Self::MarkDuplicate(_)
                | Self::RelateItems(_)
                | Self::UnrelateItems(_)
                | Self::SetOwner(_)
                | Self::SetWaiting(_)
                | Self::ClearWaiting(_)
                | Self::ReactivateWait(_)
                | Self::AnswerWait(_)
                | Self::AddSubscribers(_)
                | Self::SetSubscriptionLevel(_)
                | Self::RemoveSubscribers(_)
                | Self::ClaimItem(_)
                | Self::ClaimNextTask(_)
                | Self::ClaimNextOwnedTask(_)
                | Self::ReleaseItem(_)
                | Self::HeartbeatItem(_)
                | Self::DeleteItem(_)
                | Self::PurgeDescriptionRevisions(_)
                | Self::AddComment(_)
                | Self::ResolveThread(_)
                | Self::ReopenThread(_)
                | Self::EditComment(_)
                | Self::DeleteComment(_)
                | Self::PurgeCommentRevisions(_)
                | Self::React(_)
                | Self::Unreact(_)
                | Self::DeleteAttachment(_)
                | Self::Backup(_)
                | Self::SendMessage(_)
                | Self::ReadMessages(_)
                | Self::MarkRead(_)
                | Self::SetSettings(_)
                | Self::TestDelivery(_)
                | Self::AckInboxHook(_)
        )
    }
}

/// One RPC request flattened to the method/params envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Method and typed parameters.
    #[serde(flatten)]
    pub body: RequestBody,
    /// Idempotency metadata.
    #[serde(default)]
    pub meta: RequestMeta,
}

impl Request {
    /// Computes a SHA-256 fingerprint over the method and canonical params.
    pub fn fingerprint(&self) -> Fingerprint {
        let encoded = serde_json::to_value(&self.body).unwrap_or(Value::Null);
        let mut params = encoded.get("params").cloned().unwrap_or(Value::Null);
        if matches!(
            &self.body,
            RequestBody::RelateItems(_) | RequestBody::UnrelateItems(_)
        ) && let Some(object) = params.as_object_mut()
            && let (Some(a), Some(b)) = (
                object.get("a").and_then(Value::as_str).map(str::to_owned),
                object.get("b").and_then(Value::as_str).map(str::to_owned),
            )
        {
            let (first, second) = if a <= b { (a, b) } else { (b, a) };
            object.insert("a".to_owned(), Value::String(first));
            object.insert("b".to_owned(), Value::String(second));
        }
        fingerprint_for(self.body.name(), &params)
    }
}

fn fingerprint_for(method: &str, params: &Value) -> Fingerprint {
    let canonical = serde_json::to_string(params).unwrap_or_else(|_| "null".to_owned());
    let mut hasher = Sha256::new();
    hasher.update(method.as_bytes());
    hasher.update(b"\n");
    hasher.update(canonical.as_bytes());
    Fingerprint::from_bytes(hasher.finalize().into())
}

/// RPC response wrapper, serialized as exactly one success or error shape.
#[derive(Clone, PartialEq, Eq)]
pub enum Response {
    /// Successful result JSON.
    Ok(Value),
    /// Structured API error.
    Err(ApiError),
}

impl fmt::Debug for Response {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ok(value) => formatter
                .debug_tuple("Ok")
                .field(&redact_token_fields(value))
                .finish(),
            Self::Err(error) => formatter.debug_tuple("Err").field(error).finish(),
        }
    }
}

fn redact_token_fields(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| {
                    let value = if key == "token" {
                        Value::String("<redacted>".to_owned())
                    } else {
                        redact_token_fields(value)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(redact_token_fields).collect()),
        _ => value.clone(),
    }
}

#[derive(Debug, Default)]
enum ResponseField<T> {
    #[default]
    Missing,
    Present(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ResponseField<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::Present)
    }
}

impl Response {
    /// Serializes a typed result into a successful response value.
    pub fn ok<T: Serialize>(result: &T) -> Result<Self, serde_json::Error> {
        serde_json::to_value(result).map(Self::Ok)
    }
}

impl Serialize for Response {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        match self {
            Self::Ok(result) => {
                map.serialize_entry("ok", &true)?;
                map.serialize_entry("result", result)?;
            }
            Self::Err(error) => {
                map.serialize_entry("ok", &false)?;
                map.serialize_entry("error", error)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Response {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireResponse {
            ok: bool,
            #[serde(default)]
            result: ResponseField<Value>,
            #[serde(default)]
            error: ResponseField<ApiError>,
        }

        let wire = WireResponse::deserialize(deserializer)?;
        match (wire.ok, wire.result, wire.error) {
            (true, ResponseField::Present(result), ResponseField::Missing) => Ok(Self::Ok(result)),
            (false, ResponseField::Missing, ResponseField::Present(error)) => Ok(Self::Err(error)),
            _ => Err(serde::de::Error::custom(
                "response must contain exactly one of result or error consistent with `ok`",
            )),
        }
    }
}
