//! Version negotiation and feature discovery (§4).

use serde::{Deserialize, Serialize};

use board_core::{Agent, Cursor, EventKind, StoreId};

use crate::rpc::METHOD_NAMES;

/// Private inbox-stream event kinds announced in the manifest.
pub const INBOX_EVENT_KINDS: [&str; 7] = [
    "message_received",
    "messages_read",
    "messages_removed",
    "delivery_failed",
    "delivery_maybe_started",
    "hook_acknowledged",
    "favorites_changed",
];

/// Ephemeral SSE event names announced by the `presence` feature.
pub const PRESENCE_EVENT_KINDS: [&str; 2] = ["presence", "presence_resync"];

/// Conflict reasons understood by this protocol version.
pub const CONFLICT_REASONS: &[&str] = &[
    "version_mismatch",
    "instructions_version_mismatch",
    "board_appearance_mismatch",
    "board_order_changed",
    "status_mismatch",
    "already_owned",
    "owner_mismatch",
    "board_mismatch",
    "item_done",
    "not_a_member",
    "inbox_full",
    "idempotency_key_reused",
    "key_exists",
    "dependency_cycle",
    "duplicate_chain",
    "duplicate_status",
    "too_many_relations",
    "mark_duplicate_required",
    "not_empty",
    "last_status",
    "has_children",
    "no_status_in_category",
    "has_tasks",
    "milestone_in_use",
    "milestone_limit",
    "milestone_order_changed",
    "task_project_changed",
    "slug_taken",
    "slug_reserved",
    "too_many_aliases",
    "name_taken",
    "quota_exceeded",
    "too_many_attachments",
    "owner_only",
    "last_admin",
    "storage_full",
    "wait_cleared",
    "wait_context_other_item",
    "wait_exists",
    "ambiguous_wait",
    "too_many_waits",
    "comment_deleted",
    "revision_mismatch",
    "wiki_revision_mismatch",
    "wiki_vault_not_empty",
];

/// Board notification topics understood by this protocol version.
pub const TOPICS: &[&str] = &[
    "comment",
    "status",
    "owner",
    "subscribe",
    "board_joined",
    "instructions_changed",
    "overflow",
    "inbox_warning",
    "deps_cleared",
    "waiting_on",
    "delivery_degraded",
    "delivery_recovered",
    "delivery_repointed",
    "delivery_repoint_refused",
    "mentioned",
    "duplicate",
    "board",
    "item_created",
    "member_removed",
    "reaction",
    "role_changed",
];

/// Optional protocol behavior advertised during the handshake.
pub mod feature {
    /// Typed delivery urgency in shadow mode: stored
    /// messages and delivery payload messages carry `role` and `urgency`, a
    /// payload message also `event_id` and `seq`; `send_message` takes
    /// `urgent`; `delivery_report`. Delivery timing does not change.
    pub const DELIVERY_URGENCY: &str = "delivery.urgency";
    /// Delivery lanes and digests: an agent's
    /// `delivery_prefs` (`digest_secs`, `immediate_topics`, `digest_topics`)
    /// set through `update_agent`; each outbox row is in the `immediate` or
    /// the `digest` lane, a delivery payload carries `lane`; the
    /// `role_changed` topic. With `digest_secs` 0 (the default) delivery
    /// does not change.
    pub const DELIVERY_LANES: &str = "delivery.lanes";
    /// Comment replies, thread paging, resolution and reopening.
    pub const COMMENT_THREADS: &str = "comment.threads";
    /// `edit_comment` (author only, with saved revisions) and
    /// `list_comment_revisions`; comments carry `revision` and `edited_at`.
    pub const COMMENT_EDIT: &str = "comment.edit";
    /// `delete_comment` (a tombstone; the text is removed from the store)
    /// and `purge_comment_revisions`. A board or private inbox event whose
    /// stored payload such a write rewrote carries `redacted: true`.
    pub const COMMENT_DELETE: &str = "comment.delete";
    /// `react`, `unreact` and `list_reactions` on comments and descriptions,
    /// with the manifest's `reactions` names; comment pages carry `reactions`.
    pub const COMMENT_REACTIONS: &str = "comment.reactions";
    /// `add_comment` takes an optional `if_version`: the store adds the
    /// comment only when the item is still at that version.
    /// A daemon without this feature ignores the field.
    pub const COMMENT_IF_VERSION: &str = "comment.if_version";
    /// `add_comment` can restrict mention side effects to current board members.
    pub const COMMENT_MENTIONS_MEMBERS_ONLY: &str = "comment.mentions_members_only";
    /// Durable opt-in exec, webhook and fleet notifications.
    pub const INBOX_DELIVERY: &str = "inbox.delivery";
    /// Per-harness-session two-step hook cursors.
    pub const INBOX_HOOK: &str = "inbox.hook";
    /// Task creation and lookup accept keys shared across the board's item kinds.
    pub const TASK_KEYS: &str = "task.keys";
    /// Tasks can be nested under a parent task.
    pub const TASK_PARENT: &str = "task.parent";
    /// Task cards and parent counter events include reliable non-done child counts.
    pub const ITEM_OPEN_CHILD_COUNT: &str = "item.open_child_count";
    /// Tasks can carry pull-request references used for filtering and search.
    pub const TASK_PULL_REQUESTS: &str = "task.pull_requests";
    /// Tasks can depend on other tasks of the board; blocked tasks are skipped by `claim_next_task`.
    pub const TASK_DEPENDENCIES: &str = "task.dependencies";
    pub const TASK_CROSS_BOARD_DEPENDENCIES: &str = "task.cross_board_dependencies";
    /// Subscribers can select which item notifications they receive.
    pub const ITEM_SUBSCRIPTION_LEVELS: &str = "item.subscription_levels";
    /// Items can wait on an active agent with a question; an answer by comment clears the wait.
    pub const ITEM_WAITING: &str = "item.waiting";
    /// The daemon exposes resumable server-sent events.
    pub const EVENTS_SSE: &str = "events.sse";
    /// Mutating requests accept idempotency keys.
    pub const IDEMPOTENCY: &str = "idempotency";
    /// The daemon supports direct messages and board notifications in agent inboxes.
    pub const INBOX: &str = "inbox";
    /// The daemon exposes the resumable private inbox event stream.
    pub const INBOX_STREAM: &str = "inbox.stream";
    /// The daemon exposes item and project activity feeds.
    pub const ACTIVITY: &str = "activity";
    /// Activity supports all readable boards and source, board and project filters.
    pub const ACTIVITY_FILTERS: &str = "activity.filters";
    /// Item mutations support owner guards and explicit stealing or reopening.
    pub const ITEM_OWNER_GUARD: &str = "item.owner_guard";
    /// Degraded delivery channels are probed and recover; registrations and
    /// the `delivery.escalate_to` setting name an agent that receives
    /// `delivery_degraded` and `delivery_recovered` notifications.
    pub const DELIVERY_RECOVERY: &str = "delivery.recovery";
    /// `get_agent`, `list_agents` and `list_members` carry an optional
    /// read-only `delivery` summary (reachable, best channel health, newest
    /// finished batch) for the local administrator, the agent itself and an
    /// agent that shares a board with it.
    pub const DELIVERY_SUMMARY: &str = "delivery.summary";
    /// The failure reason `maybe_started` (the process may have started and the
    /// same messages may arrive again) and the private inbox event
    /// `delivery_maybe_started` with the attempt.
    pub const DELIVERY_MAYBE_STARTED: &str = "delivery.maybe_started";
    /// Daemon status reports held delivery channels and unresolved reaps.
    pub const DELIVERY_STATUS: &str = "delivery.status";
    /// `inbox_after` counts only known events toward its limit, returns the
    /// cursor of the last row it read (also on an empty batch) and sets
    /// `more` when more rows may follow.
    pub const INBOX_MORE: &str = "inbox.more";
    /// Item owners can report liveness through heartbeats and owner activity events.
    pub const ITEM_OWNER_ACTIVITY: &str = "item.owner_activity";
    /// Board membership roles and owner-only move policies.
    pub const BOARD_ROLES: &str = "board.roles";
    /// Admin-only board member addition, removal and role assignment.
    pub const BOARD_MEMBERS_ADMIN: &str = "board.members_admin";
    /// Admin removal can release a member's open claims with a specific reason.
    pub const BOARD_MEMBER_REMOVAL_RELEASE: &str = "board.member_removal_release";
    /// Local administrator requests may attribute events to a registered agent.
    pub const ADMIN_ON_BEHALF_OF: &str = "admin.on_behalf_of";
    /// Per-agent board watches for item creation and completion notifications.
    pub const BOARD_WATCH: &str = "board.watch";
    /// Former board slugs remain resolvable and reserved after a rename.
    pub const BOARD_SLUG_ALIASES: &str = "board.slug_aliases";
    /// Former board slugs can be listed and released, with a bounded alias count.
    pub const BOARD_ALIAS_RELEASE: &str = "board.alias_release";
    /// Items carry free-form `fields` and `status_category`; `find_items`
    /// searches across boards by field, link, owner, subscriber or category.
    pub const ITEM_FIELDS: &str = "item.fields";
    /// Daemon-derived agent and human presence.
    pub const PRESENCE: &str = "presence";
    /// Delegate parent and expiry metadata, filtered agent lists and repointing.
    pub const AGENT_DELEGATES: &str = "agent.delegates";
    /// Item text resolves @mentions, maintains subscriptions and sends addressed notices.
    pub const MENTIONS: &str = "mentions";
    /// Tasks can be marked duplicate or linked as related.
    pub const ITEM_RELATIONS: &str = "item.relations";
    /// `create_item` subscribes the item's creator, at `creator_level` or
    /// the `subscription.creator_level` setting (default `all`).
    pub const ITEM_CREATOR_SUBSCRIPTION: &str = "item.creator_subscription";
    /// Tasks can move to another board while retaining their stable item id.
    pub const ITEM_MOVE_BOARD: &str = "item.move_board";
    /// `list_boards` can filter to the caller's board memberships.
    pub const BOARD_LIST_MEMBER_FILTER: &str = "board.list_member_filter";
    /// An administrator must grant membership. `join_board` is unavailable
    /// and `not_a_member` write conflicts carry `details.self_join_allowed: false`.
    pub const BOARD_JOIN_REQUIRES_GRANT: &str = "board.join_requires_grant";
    /// `update_board` honours `append_instructions` and
    /// `if_instructions_version`.
    pub const BOARD_INSTRUCTIONS_EDIT: &str = "board.instructions_edit";
    /// Optional board icon and color on creates, updates, reads and events.
    pub const BOARD_APPEARANCE: &str = "board.appearance";
    /// `update_board` compares the expected icon and color in the write transaction.
    pub const BOARD_APPEARANCE_GUARD: &str = "board.appearance_guard";
    /// A project can store its own icon and color.
    pub const PROJECT_APPEARANCE: &str = "project.appearance";

    /// The daemon supports file attachment metadata and content routes.
    pub const ATTACHMENTS: &str = "attachments";
    pub const ATTACHMENT_PATHS: &str = "attachment.paths";
    /// Attachment uploads accept the optional `X-Board-If-Board` precondition header.
    pub const ATTACHMENT_IF_BOARD: &str = "attachment.if_board";
    /// The raw Markdown wiki write route is available.
    pub const WIKI_WRITE: &str = "wiki.write";
    /// The wiki read and list routes are available.
    pub const WIKI_READ: &str = "wiki.read";
    /// `get_unified_column` lists one status category's tasks across boards
    /// in priority, board, status and rank order, keyset-paged.
    pub const BOARD_UNIFIED_COLUMN: &str = "board.unified_column";
    /// `find_items` takes `title` (case-insensitive substring), `kind` and
    /// `prefer_board`.
    pub const ITEM_TITLE_SEARCH: &str = "item.title_search";
    /// `resolve_items` resolves a batch of item references (1 to 100) to
    /// their current board, number, kind, title, status category and optional
    /// status role, in one snapshot. A reference that does not resolve is
    /// left out, with no reason.
    pub const ITEM_RESOLVE_REFS: &str = "item.resolve_refs";
    /// Private task and project favorites, invalidations and `favorite:me`.
    pub const FAVORITES: &str = "favorites.v1";
    /// Private, revision-checked board order.
    pub const BOARD_ORDER: &str = "board.order.v1";
    /// Ordered project milestones and per-task milestone assignment.
    pub const PROJECT_MILESTONES: &str = "project.milestones";
    /// Structured questions and one-submit answers for item waits.
    pub const WAIT_QUESTIONS: &str = "wait.questions";
    /// Every wait has a `wait_id`, plain waits too, and a replacement wait
    /// gets a new one. Each event that clears or replaces a wait names the
    /// old wait in its change. `clear_waiting` takes an optional expected
    /// `wait`: another wait or no wait is `conflict/wait_cleared`.
    pub const WAIT_IDENTITY: &str = "wait.identity";
    /// Explicit consent to change a wait's recipient or force a named clear.
    pub const WAIT_GUARD: &str = "wait.guard";
    /// `query_items` lists the cards that match a filter across boards, in
    /// one of its orders, keyset-paged, optionally grouped; `facet_counts`
    /// counts them by the values of one property.
    pub const QUERY: &str = "query";
    /// `stats` gives day series of item counts and activity over a date
    /// range (at most 180 days), with board, project and owner filters.
    pub const STATS: &str = "stats";
    /// `get_wait` reads the wait and its state. For `cleared`, use
    /// `clear_kind` to check late answers and reactivation. `reactivate_wait`
    /// gives an eligible wait the same `wait_id`, questions and asker.
    /// Its `waiting_on` change has `reactivated: true`.
    pub const WAIT_REACTIVATE: &str = "wait.reactivate";
    /// When the expiry sweep disables a non-human agent with active waits,
    /// each wait stays on its card, receives one `item_updated` event whose
    /// `waiting_on` change has `target_expired: true` and equal `from`/`to`
    /// snapshots, and sends one `waiting_on` notice to its asker.
    /// `set_waiting` and `reactivate_wait` refuse an expired target.
    pub const WAIT_TARGET_EXPIRED: &str = "wait.target_expired";
    /// Each task or project holds at most one active wait per recipient.
    /// Includes structured waits on projects, `ItemCard.waits`,
    /// `ItemDetail.active_waits`, `WaitRead.waits`, `get_wait` by ID,
    /// `find_items` waiting sort and `AddCommentParams.clear_wait`.
    /// `wait_requested` remains reserved. Force and redirect use `wait.guard`.
    pub const WAIT_MULTI: &str = "wait.multi";
    /// `list_comments` and `item_history` take `newest_first`: the page
    /// lists the newest items first, and its `next` token pages to older ones.
    pub const LIST_NEWEST_FIRST: &str = "list.newest_first";
    /// Events and comments record the client surface of their write
    /// (`surface`: `cli`, `web`, `mcp`, `hook` or `api`, from the
    /// `Board-Client` request header).
    pub const EVENT_SURFACE: &str = "event.surface";
    /// Events and comments record the caller session reported through the
    /// `Board-Session` request header (`client_session`).
    pub const EVENT_CLIENT_SESSION: &str = "event.client_session";
    /// Items have an optional `estimate` in points, and boards an
    /// `estimate_scale` (`off`, `exponential`, `fibonacci`, `linear`,
    /// `tshirt`) that `update_board` sets.
    pub const ITEM_ESTIMATE: &str = "item.estimate";
    /// Items have an optional `due` date (`YYYY-MM-DD`, no time or zone)
    /// that `create_item` and `update_item` set.
    pub const ITEM_DUE: &str = "item.due";
    /// `query_items` has the `due` filter field (a date, `overdue`, `soon`,
    /// `none`, `>=` and `<=`), the `due` and `due_desc` orders, and an
    /// optional `today` param and result field.
    pub const QUERY_DUE: &str = "query.due";
    /// A keyed replay whose stored result a delete removed or replaced is
    /// `unavailable` with `retryable: false` and `details.read_first: true`:
    /// the client reads the current state before it sends the request
    /// again.
    pub const ERROR_READ_FIRST: &str = "error.read_first";
    /// The daemon refuses a write that would store an agent token (`bat_`
    /// and 52 base32 characters) in caller text: `invalid_request` with
    /// `details.reason` `token_in_text` and `details.field`, the field's path
    /// (ARCHITECTURE §9).
    pub const TEXT_TOKEN_GUARD: &str = "text.token_guard";
    /// `query_items` has the `waiting` and `waiting_desc` orders (when the
    /// wait started), valid only with a `waiting:` condition that names
    /// agents.
    pub const QUERY_WAITING_ORDER: &str = "query.waiting_order";
    /// A task wait that times out after it skipped events (a `reset` of its
    /// event stream, `snapshot_required`, or on stdio a new watch round after
    /// a credential retry or a resume) says so: the MCP
    /// `board_task_wait` result and `board task wait --json` carry the
    /// optional `may_have_missed: true`, because the task may have entered
    /// and left the status in that gap. A plain timeout has no such field.
    pub const TASK_WAIT_MISSED: &str = "task.wait_missed";
    /// MCP over Streamable HTTP at `/mcp` (`boardd --mcp-http`; ADR 0002).
    /// Announced only by a daemon that serves it.
    pub const MCP_HTTP: &str = "mcp.http";
    /// Experimental MCP Events (`events/list`, `events/poll`) on stdio and
    /// HTTP (`boardd --mcp-events`; ADR 0002). Announced only by a daemon
    /// that serves them, separately from `mcp.http`.
    pub const MCP_EVENTS: &str = "mcp.events";
}

/// Configured daemon limits, when supplied by the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestLimits {
    /// Maximum UTF-8 Markdown bytes in one wiki page or write body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wiki_max_page_bytes: Option<u64>,
    /// Maximum permitted size of one attachment, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_max_bytes: Option<u64>,
    /// Maximum total attachment bytes on one board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_board_quota_bytes: Option<u64>,
    /// Maximum attachment bytes across the daemon, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_total_bytes: Option<u64>,
    /// Active presence window in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_window_secs: Option<u64>,
    /// Maximum structured questions in one wait group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_questions_max: Option<u64>,
    /// Maximum question id length in ASCII bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_question_id_max_bytes: Option<u64>,
    /// Maximum question header length in Unicode characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_question_header_max_chars: Option<u64>,
    /// Maximum prompt length in Unicode characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_question_prompt_max_chars: Option<u64>,
    /// Maximum options on one question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_options_max: Option<u64>,
    /// Maximum option label length in Unicode characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_option_label_max_chars: Option<u64>,
    /// Maximum option description length in Unicode characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_option_description_max_chars: Option<u64>,
    /// Maximum context reference length in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_context_max_bytes: Option<u64>,
    /// Maximum rendered legacy wait text in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_rendered_max_bytes: Option<u64>,
    /// Maximum freeform answer length in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_answer_freeform_max_bytes: Option<u64>,
    /// Maximum rendered answer comment length in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_answer_comment_max_bytes: Option<u64>,
    /// Most conditions in one filter (`parse_filter`, `query_items`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_max_conditions: Option<u64>,
    /// Most values in one filter condition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_max_values: Option<u64>,
    /// Longest filter text, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_max_text_bytes: Option<u64>,
    /// The time one `query_items` page can use in the store, in
    /// milliseconds. After it, the page fails as `unavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_page_budget_ms: Option<u64>,
    /// Most groups in one grouped `query_items` or one `facet_counts` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_max_groups: Option<u64>,
    /// Most sub-groups in one grouped `query_items` result, across its groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_max_sub_groups: Option<u64>,
}

/// Capabilities supported by a daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// RPC method names supported by the daemon.
    pub methods: Vec<String>,
    /// Optional behavior flags supported by the daemon.
    pub features: Vec<String>,
    /// Event kinds the daemon can send.
    pub events: Vec<String>,
    /// Optional daemon-configured limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<ManifestLimits>,
    /// Conflict reasons emitted by this daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_reasons: Vec<String>,
    /// Notification topics emitted by this daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<String>,
    /// Reaction names `react` accepts (feature `comment.reactions`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<String>,
}

impl Manifest {
    /// Builds the manifest for this crate's current method and event set.
    pub fn current() -> Self {
        Self::current_with_presence_window(300)
    }

    /// Builds the current manifest with this daemon's configured presence window.
    pub fn current_with_presence_window(presence_window_secs: u64) -> Self {
        let mut events: Vec<_> = EventKind::ALL
            .iter()
            .map(|kind| kind.as_str().to_owned())
            .collect();
        events.extend(INBOX_EVENT_KINDS.into_iter().map(str::to_owned));
        events.extend(PRESENCE_EVENT_KINDS.into_iter().map(str::to_owned));
        Self {
            methods: METHOD_NAMES.iter().map(|name| (*name).to_owned()).collect(),
            features: [
                feature::TASK_KEYS,
                feature::TASK_PARENT,
                feature::ITEM_OPEN_CHILD_COUNT,
                feature::TASK_PULL_REQUESTS,
                feature::TASK_DEPENDENCIES,
                feature::TASK_CROSS_BOARD_DEPENDENCIES,
                feature::ITEM_SUBSCRIPTION_LEVELS,
                feature::ITEM_WAITING,
                feature::EVENTS_SSE,
                feature::IDEMPOTENCY,
                feature::INBOX,
                feature::INBOX_STREAM,
                feature::INBOX_DELIVERY,
                feature::INBOX_HOOK,
                feature::ACTIVITY,
                feature::ACTIVITY_FILTERS,
                feature::ITEM_OWNER_GUARD,
                feature::ATTACHMENTS,
                feature::ATTACHMENT_PATHS,
                feature::ATTACHMENT_IF_BOARD,
                feature::WIKI_WRITE,
                feature::WIKI_READ,
                feature::DELIVERY_RECOVERY,
                feature::DELIVERY_SUMMARY,
                feature::ITEM_OWNER_ACTIVITY,
                feature::BOARD_ROLES,
                feature::BOARD_MEMBERS_ADMIN,
                feature::BOARD_MEMBER_REMOVAL_RELEASE,
                feature::ADMIN_ON_BEHALF_OF,
                feature::BOARD_WATCH,
                feature::BOARD_SLUG_ALIASES,
                feature::BOARD_ALIAS_RELEASE,
                feature::BOARD_LIST_MEMBER_FILTER,
                feature::ITEM_FIELDS,
                feature::AGENT_DELEGATES,
                feature::PRESENCE,
                feature::MENTIONS,
                feature::ITEM_RELATIONS,
                feature::ITEM_CREATOR_SUBSCRIPTION,
                feature::ITEM_MOVE_BOARD,
                feature::BOARD_INSTRUCTIONS_EDIT,
                feature::BOARD_APPEARANCE,
                feature::BOARD_APPEARANCE_GUARD,
                feature::PROJECT_APPEARANCE,
                feature::BOARD_UNIFIED_COLUMN,
                feature::ITEM_TITLE_SEARCH,
                feature::WAIT_QUESTIONS,
                feature::QUERY,
                feature::COMMENT_THREADS,
                feature::EVENT_SURFACE,
                feature::EVENT_CLIENT_SESSION,
                feature::ITEM_ESTIMATE,
                feature::COMMENT_EDIT,
                feature::COMMENT_DELETE,
                feature::COMMENT_REACTIONS,
                feature::COMMENT_IF_VERSION,
                feature::COMMENT_MENTIONS_MEMBERS_ONLY,
                feature::DELIVERY_URGENCY,
                feature::DELIVERY_MAYBE_STARTED,
                feature::DELIVERY_STATUS,
                feature::INBOX_MORE,
                feature::ITEM_DUE,
                feature::QUERY_DUE,
                feature::ERROR_READ_FIRST,
                feature::TEXT_TOKEN_GUARD,
                feature::QUERY_WAITING_ORDER,
                feature::WAIT_IDENTITY,
                feature::WAIT_GUARD,
                feature::WAIT_MULTI,
                feature::TASK_WAIT_MISSED,
                feature::STATS,
                feature::WAIT_REACTIVATE,
                feature::DELIVERY_LANES,
                feature::LIST_NEWEST_FIRST,
                feature::WAIT_TARGET_EXPIRED,
                feature::ITEM_RESOLVE_REFS,
                feature::FAVORITES,
                feature::BOARD_ORDER,
                feature::PROJECT_MILESTONES,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            events,
            limits: Some(ManifestLimits {
                wiki_max_page_bytes: Some(board_core::limits::DEFAULT_WIKI_PAGE_BYTES),
                attachment_max_bytes: None,
                attachment_board_quota_bytes: None,
                attachment_total_bytes: None,
                presence_window_secs: Some(presence_window_secs),
                wait_questions_max: Some(board_core::limits::MAX_WAIT_QUESTIONS as u64),
                wait_question_id_max_bytes: Some(
                    board_core::limits::MAX_WAIT_QUESTION_ID_BYTES as u64,
                ),
                wait_question_header_max_chars: Some(
                    board_core::limits::MAX_WAIT_QUESTION_HEADER_CHARS as u64,
                ),
                wait_question_prompt_max_chars: Some(
                    board_core::limits::MAX_WAIT_QUESTION_PROMPT_CHARS as u64,
                ),
                wait_options_max: Some(board_core::limits::MAX_WAIT_OPTIONS as u64),
                wait_option_label_max_chars: Some(
                    board_core::limits::MAX_WAIT_OPTION_LABEL_CHARS as u64,
                ),
                wait_option_description_max_chars: Some(
                    board_core::limits::MAX_WAIT_OPTION_DESCRIPTION_CHARS as u64,
                ),
                wait_context_max_bytes: Some(board_core::limits::MAX_WAIT_CONTEXT_BYTES as u64),
                wait_rendered_max_bytes: Some(
                    board_core::limits::MAX_WAITING_QUESTION_BYTES as u64,
                ),
                wait_answer_freeform_max_bytes: Some(
                    board_core::limits::MAX_WAIT_ANSWER_FREEFORM_BYTES as u64,
                ),
                wait_answer_comment_max_bytes: Some(board_core::limits::MAX_COMMENT_BYTES as u64),
                filter_max_conditions: Some(board_core::limits::MAX_FILTER_CONDITIONS as u64),
                filter_max_values: Some(board_core::limits::MAX_FILTER_VALUES as u64),
                filter_max_text_bytes: Some(board_core::limits::MAX_FILTER_TEXT_BYTES as u64),
                query_page_budget_ms: Some(board_core::limits::QUERY_PAGE_BUDGET_MS),
                query_max_groups: Some(board_core::limits::MAX_QUERY_GROUPS as u64),
                query_max_sub_groups: Some(board_core::limits::MAX_QUERY_SUB_GROUPS as u64),
            }),
            conflict_reasons: CONFLICT_REASONS
                .iter()
                .map(|reason| (*reason).to_owned())
                .collect(),
            topics: TOPICS.iter().map(|topic| (*topic).to_owned()).collect(),
            reactions: board_core::ReactionName::ALL
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect(),
        }
    }

    /// Whether this manifest advertises `method`.
    pub fn has_method(&self, method: &str) -> bool {
        self.methods.iter().any(|known| known == method)
    }

    /// Whether this manifest advertises `feature`.
    pub fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|known| known == feature)
    }
}

/// Successful response to the initial hello request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// Negotiated protocol version.
    pub protocol: u32,
    /// Daemon package version.
    pub version: String,
    /// Build identifier.
    pub build: String,
    /// Stable id of the store.
    pub store_id: StoreId,
    /// Authenticated agent, if the hello request carried a token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Agent>,
    /// Methods, features, and events supported by the daemon.
    pub manifest: Manifest,
    /// Current event-log position.
    pub cursor: Cursor,
}
