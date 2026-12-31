// Wire types of the boardd HTTP/JSON API, protocol 4 (ARCHITECTURE §3, §4, §5).
// Field names are snake_case exactly as serialized by `board-protocol`; the
// golden file `crates/board-protocol/src/snapshots/*wire_contract.snap` is
// the reference. Optional fields are absent (never null) when empty.

export type BoardId = string; // brd_…
export type StatusId = string; // sts_…
export type TaskId = string; // tsk_…
export type ProjectId = string; // prj_…
/** A task or a project id; the prefix tells the kind. */
export type ItemId = TaskId | ProjectId;
export type LabelId = string; // lbl_…
export type StoreId = string; // dbs_…
export type AgentId = string; // agt_…
/** `<store_id>.<seq>.<tag>`, opaque except for the store id prefix. */
export type Cursor = string;
export type PageToken = string;
/** Unix milliseconds. */
export type Timestamp = number;

export type ItemKind = "task" | "project";

/** The kind an item id names, from its prefix. */
export function kindOfId(id: string): ItemKind | undefined {
  return id.startsWith("tsk_") ? "task" : id.startsWith("prj_") ? "project" : undefined;
}

export type StatusCategory =
  | "backlog"
  | "queued"
  | "active"
  | "review"
  | "blocked"
  | "done"
  | "unknown";

export type Priority = "none" | "low" | "medium" | "high" | "urgent" | "unknown";

// ---- Agents ----------------------------------------------------------------

export type AgentKind = "agent" | "human" | "unknown";
export type AgentState = "active" | "disabled" | "unknown";

/** A registered agent; humans are agents of kind `human` (ARCHITECTURE §3). */
export interface Agent {
  id: AgentId;
  /** Unique, case-insensitive. */
  name: string;
  kind: AgentKind;
  display_name?: string;
  harness?: string;
  harness_ref?: string;
  state: AgentState;
  created_at: Timestamp;
  last_seen_at?: Timestamp;
  /** Manifest feature `presence`. */
  presence?: Presence;
  /** A delegate's parent (phase 11; a ref or a bare id). */
  parent?: AgentRef | AgentId;
  /** Manifest feature `delivery.summary`; absent when the reader may not see it. */
  delivery?: DeliveryReach;
}

/**
 * Whether new messages reach an agent by push: typed health
 * and the last finished delivery, never a channel's id, kind or detail.
 * Absent means unknown, never unreachable; an unknown `state` is not reachable.
 */
export interface DeliveryReach {
  reachable: boolean;
  /** `ok`, `retrying`, `degraded`, `no_channel` or `inactive`; a newer daemon may send another value. */
  state: string;
  /** Absent until a delivery batch has finished. */
  last?: { /** `delivered` or `failed` (a newer daemon may send another value). */ result: string; at: Timestamp };
}

/** An agent named on a record, with its name denormalised when written. */
export interface AgentRef {
  id: AgentId;
  name: string;
  /**
   * Presence when the read was served (manifest feature `presence`); absent
   * from reads that cannot include it and from events. Only a hint: the
   * session's presence cache (`store/presence.ts`) is the authority.
   */
  presence?: Presence;
  /**
   * A delegate's parent (phase 11, not frozen yet: a ref or a bare id is
   * accepted); absent for everyone else.
   */
  parent?: AgentRef | AgentId;
}

// ---- Presence (phase 14, manifest feature `presence`) -----------------------

export const PRESENCE_FEATURE = "presence";

/** Derived by the daemon; an unknown value is shown as inactive. */
export type PresenceState = "active" | "inactive" | "disabled" | "expired" | "unknown";

export interface Presence {
  state: PresenceState;
  /** Rounded down to the minute; absent when never seen. */
  last_seen_at?: Timestamp;
}

/**
 * Orders presence: revs of one daemon incarnation compare by `counter`;
 * revs of another incarnation are not comparable (re-snapshot).
 */
export interface PresenceRev {
  incarnation: string;
  counter: number;
}

/** An ephemeral `event: presence` SSE frame (streams opened with `?presence=1`): no id, no seq. */
export interface PresenceFrame {
  agent: AgentRef;
  presence: Presence;
  presence_rev: PresenceRev;
}

export interface PresenceResult {
  items: { agent: AgentId; presence: Presence }[];
  presence_rev: PresenceRev;
}

// ---- Boards, statuses, labels ------------------------------------------------

// ---- Board roles (phase 10, manifest feature `board.roles`) -----------------

export const BOARD_ROLES_FEATURE = "board.roles";

/** A member's role on a board; an unknown value is treated as `member`. */
export type BoardRole = "admin" | "member" | "unknown";

/**
 * Who may change an item's status or release it: `any` member, or only the
 * item's `owner` and board admins (`conflict/owner_only` otherwise). An
 * unknown value is treated as `any`.
 */
export type MovePolicy = "any" | "owner" | "unknown";

/** Items have an optional `estimate` and boards an `estimate_scale`. */
export const ITEM_ESTIMATE_FEATURE = "item.estimate";

/** Items have an optional `due` date, `YYYY-MM-DD` with no time or zone. */
export const ITEM_DUE_FEATURE = "item.due";
export const PROJECT_MILESTONES_FEATURE = "project.milestones";

export type MilestoneId = string;

export interface ProjectMilestone {
  id: MilestoneId;
  project_id: ProjectId;
  name: string;
  position: number;
}

export interface MilestoneRef {
  id: MilestoneId;
  name: string;
}

export interface MilestoneCounts {
  scope: number;
  started: number;
  completed: number;
}

export interface MilestoneRow {
  milestone: ProjectMilestone;
  counts: MilestoneCounts;
}

/**
 * A board's estimate scale: which points an item may be estimated
 * at, and their labels (`estimate.ts`). `off` hides estimates; an unknown
 * scale from a newer daemon reads as off.
 */
export type EstimateScale = "off" | "exponential" | "fibonacci" | "linear" | "tshirt" | "unknown";

/** A board's list/event projection: everything but the instructions text. */
export interface BoardSummary {
  id: BoardId;
  slug: string;
  name: string;
  icon?: string;
  color?: string;
  description?: string;
  instructions_version: number;
  /** Absent from an older daemon: `any`. */
  move_policy?: MovePolicy;
  /** Absent from an older daemon: `off`. */
  estimate_scale?: EstimateScale;
  version: number;
  created_by: AgentRef;
  created_at: Timestamp;
  updated_at: Timestamp;
  /**
   * The signed-in viewer's role on this board; absent when not a member or
   * when the daemon did not populate the field (fall back to `list_members`).
   */
  viewer_role?: BoardRole;
}

/** A board with its orchestration instructions (markdown, may be empty). */
export interface Board extends BoardSummary {
  instructions: string;
}

export interface Status {
  id: StatusId;
  board_id: BoardId;
  kind: ItemKind;
  name: string;
  category: StatusCategory;
  position: number;
  color?: string;
  /**
   * The board's `Duplicate` status (manifest feature `item.relations`): found
   * by role, never by name (admins may rename it). Absent on every other
   * status; another value is one this client does not know.
   */
  role?: StatusRole;
}

/** A status's role (phase 16): `duplicate` marks the board's Duplicate status. */
export type StatusRole = "duplicate" | (string & {});

export type LabelAppliesTo = "any" | "task" | "project" | "unknown";

export interface Label {
  id: LabelId;
  board_id: BoardId;
  name: string;
  color?: string;
  description?: string;
  /** The label group (a parent label) this label is exclusive within. */
  group?: LabelId;
  applies_to: LabelAppliesTo;
  created_by: AgentRef;
  created_at: Timestamp;
  updated_at: Timestamp;
  version: number;
}

export interface Member {
  agent: AgentRef;
  /** Parent identity when this member is a delegate. */
  parent?: AgentRef | AgentId;
  joined_at: Timestamp;
  /** Absent from an older daemon (no `board.roles`). */
  role?: BoardRole;
  /** The member's push reach (`delivery.summary`); absent when the reader may not see it. */
  delivery?: DeliveryReach;
}

// ---- Items -------------------------------------------------------------------

/** The list/board/event projection of a task or project (no description, no links). */
export interface ItemCard {
  id: ItemId;
  board_id: BoardId;
  kind: ItemKind;
  number: number;
  key?: string;
  title: string;
  status_id: StatusId;
  /**
   * The current status's category, projected by the daemon when the card is
   * read or emitted (never stored); absent from older daemons, where the
   * status's own category stands in (manifest feature `item.fields`).
   */
  status_category?: StatusCategory;
  /** Base-62, compared bytewise (plain `<` on these ASCII strings). */
  rank: string;
  owner?: AgentRef;
  /** Absent when empty. */
  subscriber_ids?: AgentId[];
  subscriber_count: number;
  priority: Priority;
  /** Points; absent when not estimated. Can be off the board's current scale. */
  estimate?: number;
  /** Due date `YYYY-MM-DD`, no time or zone; a project's target date. Absent when none. */
  due?: string;
  /** Label ids; absent when empty. */
  labels?: LabelId[];
  /** Task only: its project. */
  project_id?: ProjectId;
  /** Task only: its project milestone (`project.milestones`). */
  milestone?: MilestoneRef;
  /** Task only: its parent task. */
  parent_id?: TaskId;
  /**
   * Task only: pull-request references, canonical lowercase `owner/repo#123`,
   * sorted; absent when empty (manifest feature `task.pull_requests`).
   */
  pull_requests?: string[];
  /**
   * Waiting on someone (manifest feature `item.waiting`): the agent asked,
   * the question (item content written by an agent: shown as text, never
   * HTML), when and by whom it was asked; all absent when not waiting.
   */
  waiting_on?: AgentRef;
  waiting_by?: AgentRef;
  waiting_question?: string;
  waiting_since?: Timestamp;
  /**
   * A structured wait (manifest feature `wait.questions`): the active group's
   * id and its questions; `waiting_question` stays a readable rendering.
   * Agent-written text throughout. Absent for a plain wait.
   */
  wait_id?: WaitId;
  waiting_questions?: WaitQuestion[];
  waits?: WaitEntry[];
  question_count?: number;
  /**
   * Free-form `key → value` fields, ordered by key (at most 32); absent when
   * empty. Agent-written: rendered as text, never markdown or HTML.
   */
  fields?: Record<string, string>;
  version: number;
  comment_count: number;
  /**
   * The item's attachments plus its comments' (manifest feature
   * `attachments`): a counter like `comment_count`, applied by event seq.
   * Absent from daemons without the feature (read as 0).
   */
  attachment_count?: number;
  /** Task only: its direct child tasks (sub-tasks). */
  child_count?: number;
  /**
   * Task only: its child tasks not in a `done`-category status (manifest
   * feature `item.open_child_count`); `child_count - open_child_count`
   * are done. A counter applied by event seq, like `child_count`. Absent from
   * daemons without the feature: never read it as 0 (no progress shows then).
   */
  open_child_count?: number;
  /**
   * Task only: its dependencies not in a `done`-category status. Absent,
   * with `dep_count`, when the task has no dependencies.
   */
  open_deps?: number;
  /** Task only: how many dependencies it has; absent when none. */
  dep_count?: number;
  /**
   * Task only: the task this one duplicates (its canonical), set and cleared
   * with the relation and versioned with the card (manifest feature
   * `item.relations`); absent when it duplicates nothing.
   */
  duplicate_of?: DuplicateOf;
  /** Project only. */
  task_count?: number;
  /** Project only: tasks not in a `done` status. */
  open_task_count?: number;
  created_by: AgentRef;
  created_at: Timestamp;
  updated_at: Timestamp;
  status_changed_at: Timestamp;
  claimed_at?: Timestamp;
  completed_at?: Timestamp;
  /**
   * When the current owner last acted on the item. It may be absent for an
   * assigned owner. `owner_activity` events can advance it without a version
   * bump and are reconciled by seq (manifest feature `item.owner_activity`).
   */
  owner_active_at?: Timestamp;
  /**
   * Set at assignment, at a claim, or when a move reopens a task.
   * Absent on legacy rows.
   */
  owner_assigned_at?: Timestamp;
}

/**
 * Whether an `item_updated`'s `fields` name only `status_category`: the
 * daemon emits one per item of a status whose category changed, with the
 * card's new projection, no `changes` and **no version bump** (so it applies
 * at an equal version).
 */
export function isCategoryOnly(fields: readonly unknown[]): boolean {
  return fields.length > 0 && fields.every((field) => field === "status_category");
}

export type LinkKind = "pr" | "issue" | "branch" | "commit" | "worktree" | "session" | "url" | "other" | "unknown";

/** Every link kind a client may write. */
export const LINK_KINDS: readonly Exclude<LinkKind, "unknown">[] = ["pr", "issue", "branch", "commit", "worktree", "session", "url", "other"];

/** A link on an item: agent-written, so only an http(s)/mailto target is ever clickable. */
export interface Link {
  kind: LinkKind;
  target: string;
  title?: string;
}

/** A card's canonical task (phase 16): enough to link to it, on its own board when elsewhere. */
export interface DuplicateOf {
  id: TaskId;
  board_id: BoardId;
  number: number;
}

export interface ResolvedRef {
  ref: string;
  item: {
    id: ItemId;
    board_id: BoardId;
    board_slug: string;
    number: number;
    kind: ItemKind;
    title: string;
    status_category: StatusCategory;
  };
}

// ---- Task relations (phase 16, manifest feature `item.relations`) -----------

export const RELATIONS_FEATURE = "item.relations";

/** A related task as `get_item` and the relation events name it, read live (may be on another board). */
export interface RelatedItem {
  id: TaskId;
  board_id: BoardId;
  number: number;
  title: string;
  status_category?: StatusCategory;
}

/** How a relation reads from the item that holds it (`duplicated_by` is `duplicates` seen from the canonical). */
export type RelationKind = "duplicates" | "duplicated_by" | "related" | "unknown";

/** One relation as seen from an item. */
export interface Relation {
  kind: RelationKind;
  item: RelatedItem;
}

/** `get_item`'s relations, complete (each kind at most `MAX_RELATIONS`). */
export interface ItemRelations {
  duplicate_of?: RelatedItem;
  duplicates?: RelatedItem[];
  related?: RelatedItem[];
}

/** At most this many `related` per task and duplicates per canonical (`conflict/too_many_relations`). */
export const MAX_RELATIONS = 64;

/** Why an item's relations changed (`relations_changed.reason`); another value reads as `unknown`. */
export type RelationsReason = "marked" | "repointed" | "replaced" | "related" | "unrelated" | "reopened" | "deleted" | "unknown";

/**
 * `relations_changed` data, item-scoped and written on each end whose
 * relations changed. `item` is the card when that item's card changed (its
 * `duplicate_of`); `derived` marks bookkeeping done as a side effect of the
 * actor's action on another task (re-pointing, replacing, reopening, deletion).
 */
export interface RelationsChanged {
  item_id: TaskId;
  item?: ItemCard;
  added?: Relation[];
  removed?: Relation[];
  reason: RelationsReason;
  derived?: boolean;
}

/** A dependent whose edge a mark moved to the canonical task (`--repoint-deps`). */
export interface RepointedDependent {
  dependent: RelatedItem;
  to: RelatedItem;
}

/**
 * On a move, claim or release that reopened a former duplicate: the
 * relation cleared and the dependency edges its marks had moved (they are not
 * moved back).
 */
export interface ClearedRelation {
  canonical: RelatedItem;
  /** Entries are `{dependent, to}`; a bare `RelatedItem` (the dependent) is read too. */
  repointed?: Array<RepointedDependent | RelatedItem>;
}

/** `mark_duplicate`'s result (every list at most 64; the subscriber lists 65). */
export interface MarkDuplicateResult {
  item: ItemCard;
  canonical: ItemCard;
  repointed?: RelatedItem[];
  not_repointed?: Array<{ item: RelatedItem; reason: "cycle" | "not_a_member" | (string & {}) }>;
  subscribed?: AgentRef[];
  not_subscribed?: Array<{ agent: AgentRef; reason: "limit" | "not_a_member" | "inactive" | (string & {}) }>;
  cursor: Cursor;
  replayed: boolean;
}

/**
 * `relate_items` / `unrelate_items`: the stored relation after the write (`a`
 * before `b` by id for `related`); absent (or null) after an unrelate.
 */
export interface RelationWritten {
  relation?: { kind: RelationKind | (string & {}); a: TaskId | RelatedItem; b: TaskId | RelatedItem } | null;
  cursor: Cursor;
  replayed: boolean;
}

/**
 * Conflict reasons of task relations: `duplicate_chain { canonical }` (the
 * canonical duplicates another task: retry with that one),
 * `duplicate_status` (the Duplicate status cannot be deleted or
 * recategorized), `too_many_relations { limit }` and
 * `mark_duplicate_required { status }` (a plain move into the Duplicate
 * status).
 */
export type RelationConflict = "duplicate_chain" | "duplicate_status" | "too_many_relations" | "mark_duplicate_required";

/** A task's dependency or dependent as `get_item` lists it. */
export interface DependencyRef {
  id: TaskId;
  number: number;
  title: string;
  /** Its status on its own board (a status of another board when `board` is present). */
  status_id: StatusId;
  /** Whether its status's category is `done`. */
  done: boolean;
  /** Its board, present only when it is not the item's board (manifest feature `task.cross_board_dependencies`). */
  board?: BoardRef;
}

/** A board named in another board's item: its id and slug. */
export interface BoardRef {
  id: BoardId;
  slug: string;
}

/** The manifest feature behind dependencies on tasks of other boards and `get_item`'s `dependents`. */
export const CROSS_BOARD_DEPENDENCIES_FEATURE = "task.cross_board_dependencies";

// ---- Moving a task to another board (phase 17, manifest feature `item.move_board`) ----
//
// The contract is `move_item_board` in docs/ARCHITECTURE.md.

/** `move_item_board`, `item_board_changed`, topic `board`, conflict `no_status_in_category`. */
export const MOVE_BOARD_FEATURE = "item.move_board";

/** The event kind of a move to another board: a departure row on the source, an arrival row on the target. */
export const ITEM_BOARD_CHANGED = "item_board_changed";

/** A board's most members (`invalid_request` "at most 1000 members per board" when an auto-join would pass it). */
export const MAX_BOARD_MEMBERS = 1000;

/** `move_item_board`'s parameters (keyed like every mutation). */
export interface MoveItemBoardParams {
  item: string;
  /** The target board's id or slug. */
  to_board: string;
  /** A task status of the target (id or name); absent: the first one in the item's category. */
  status?: string;
  /** A project item of the target (id or ref); absent: the project is cleared. */
  project?: string;
  message?: string;
  if_version?: number;
  if_owner?: IfOwner;
}

/** Where a moved task was (the result) or is (an event's `from` and `to`). */
export interface BoardPlace {
  board_id: BoardId;
  /** Absent from the result's `from`; the events carry it. */
  slug?: string;
  number: number;
}

/** `move_item_board`'s answer. */
export interface MoveItemBoardResult {
  /** The card after the move, on the target board. */
  item: ItemCard;
  from: BoardPlace;
  dropped_labels?: LabelSnapshot[];
  cleared?: { project?: ItemSnapshot; parent?: ItemSnapshot };
  /** People auto-joined to the target (owner, subscribers, the waited-on agent). */
  joined?: AgentRef[];
  cursor: Cursor;
  replayed: boolean;
  /** The caller's inbox cursor, when the move also notified the caller. */
  inbox_cursor?: Cursor;
}

/**
 * `item_board_changed` data. Two rows per move in one transaction: the
 * departure (`departure: true`, on the source board's feed) and the arrival
 * (on the target's). Each carries the card after the move.
 */
export interface ItemBoardChanged {
  item: ItemCard;
  departure?: boolean;
  from: BoardPlace;
  to: BoardPlace;
  message?: string;
  changes?: ItemChange[];
}

/**
 * How much a subscriber hears (manifest feature `item.subscription_levels`):
 * `all` everything (comments too), `status` status,
 * ownership and dependency changes (the default), `none` nothing (still
 * subscribed). `unknown` is a level this client does not know; it never
 * sends it.
 */
export type SubscriptionLevel = "all" | "status" | "none" | "unknown";

/** Every level a client may write, in the order the UI offers them. */
export const SUBSCRIPTION_LEVELS: readonly Exclude<SubscriptionLevel, "unknown">[] = ["all", "status", "none"];

export const SUBSCRIPTION_LEVELS_FEATURE = "item.subscription_levels";

/** A subscriber with its level, as `get_item` lists it. */
export interface Subscription {
  agent: AgentRef;
  level: SubscriptionLevel;
}

/** `get_item`'s item: the card fields plus the description, links and dependencies. */
export interface ItemDetail extends ItemCard {
  active_waits?: { wait_id: WaitId; question: string; questions?: WaitQuestion[] }[];
  /** Markdown; absent or empty when there is none. */
  description?: string;
  /** Absent when empty. */
  links?: Link[];
  /** Task only: sorted by (board slug, number); absent when empty. */
  dependencies?: DependencyRef[];
  /**
   * Task only: the tasks that depend on this one, on any board, sorted by
   * (board slug, number); absent when empty (manifest feature
   * `task.cross_board_dependencies`).
   */
  dependents?: DependencyRef[];
  /** The subscribers with their levels, sorted by agent id; absent when empty. */
  subscribers?: Subscription[];
  /**
   * The current mentions in the title and the description (manifest feature
   * `mentions`); absent when none. Offsets are into the text this read
   * returned.
   */
  mentions?: ItemMention[];
  /** Task only: its relations, complete (manifest feature `item.relations`). */
  relations?: ItemRelations;
}

// ---- Mentions (phase 15, manifest feature `mentions`) ------------------------

export const MENTIONS_FEATURE = "mentions";

/** Cards carry `open_child_count`: sub-task progress. */
export const OPEN_CHILD_COUNT_FEATURE = "item.open_child_count";

/**
 * One `@name` in a stored text, bound to the agent resolved when the text was
 * saved. `start` and `len` are UTF-8 **byte** offsets of the whole span
 * (including `@`); `mentions.ts` converts them to string indexes.
 */
export interface MentionOccurrence {
  agent: AgentRef;
  start: number;
  len: number;
}

/** Where a mention is: an item's title or description, or a comment. */
export type MentionSourceKind = "title" | "description" | "comment" | "unknown";

export interface MentionSource {
  kind: MentionSourceKind;
  /** For a comment. */
  comment_id?: string;
}

/** A title or description occurrence, as `get_item` lists it. */
export interface ItemMention extends MentionOccurrence {
  source: { kind: "title" | "description" | "unknown" };
}

/** Why a name typed as `@name` mentions no one. */
export type UnresolvedReason = "unknown" | "disabled" | "limit";

export interface UnresolvedMention {
  name: string;
  reason: UnresolvedReason | "other";
}

/** A mentioned agent the write could not subscribe (the mention and its notice still stand). */
export interface NotSubscribed {
  agent: AgentRef;
  reason: "subscriber_limit" | "membership_limit" | "unknown";
}

export interface MentionNotice {
  agent: AgentRef;
  notice: "sent" | "coalesced" | "rate_limited" | "unknown";
}

/**
 * What a write that saved text did with its mentions (`create_item`,
 * `update_item`, `add_comment`); every field absent when empty. A keyed
 * replay returns the original values.
 */
export interface MentionOutcome {
  /** The distinct agents mentioned by the texts this write saved. */
  mentioned?: AgentRef[];
  unresolved_mentions?: UnresolvedMention[];
  /** How many more unresolved names the write did not list (it lists 20). */
  unresolved_omitted?: number;
  not_subscribed?: NotSubscribed[];
  /** One per newly mentioned agent who is not the author. */
  mention_notices?: MentionNotice[];
}

/** One entry of `mentions_of`: a current occurrence of the agent, deduplicated per source. */
export interface MentionOf {
  item: ItemCard;
  source: MentionSource;
  mentioned_by: AgentRef;
  at: Timestamp;
}

export interface Comment {
  id: string;
  item_id: ItemId;
  author: AgentRef;
  body: string;
  /** Kept on the wire for older clients; not shown (a `progress` note reads as a comment). Deprecated after the first release. */
  kind: "comment" | "progress" | "unknown";
  created_at: Timestamp;
  /** The comment's mentions (manifest feature `mentions`); absent when none. */
  mentions?: MentionOccurrence[];
  /** The comment's attachments as of the read; absent when none (or before the feature). */
  attachments?: Attachment[];
  /** The structured answers this comment carries when it answered a wait (`wait.questions`). */
  structured?: StructuredWaitAnswers;
  /** The root comment this one replies to (manifest feature `comment.threads`); absent for a root. */
  reply_to?: string;
  /** On a root: when its thread was resolved; absent while open. */
  resolved_at?: Timestamp;
  /** On a root: who resolved its thread. */
  resolved_by?: AgentRef;
  /** On a root: the reply that answers its thread, when one was chosen. */
  resolved_by_comment?: string;
  /** The client it was written through (feature `event.surface`). */
  surface?: string;
}

// ---- Structured waits (manifest feature `wait.questions`) ---------

export type WaitId = string; // wqt_…

/** One question in a structured wait. All text is agent-written. */
export interface WaitQuestion {
  /** Unique within the group. */
  id: string;
  /** A short heading (at most 24 characters). */
  header: string;
  /** The prompt, in markdown (at most 2,000 characters). */
  question: string;
  /** At most 8; absent for a freeform-only question. */
  options?: WaitOption[];
  multi_select?: boolean;
  /** The recommended option's index. */
  recommended?: number;
  /** An http(s) URL or an attachment id (`att_…`). */
  context?: string;
}

export interface WaitOption {
  label: string;
  description?: string;
}

/** One answer as sent: option indexes and an optional freeform text. */
export interface WaitAnswer {
  question_id: string;
  selected?: number[];
  freeform?: string;
}

/** One answer as recorded: the chosen options with their labels at answer time. */
export interface ResolvedWaitAnswer {
  question_id: string;
  selected?: { index: number; label: string }[];
  freeform?: string;
}

export interface StructuredWaitAnswers {
  wait_id: WaitId;
  answers: ResolvedWaitAnswer[];
}

export interface AnswerWaitWritten {
  item: ItemCard;
  comment: Comment;
  comment_count: number;
  cursor: Cursor;
  replayed: boolean;
  inbox_cursor?: Cursor;
}

// (No constants here: this module is in the entry chunk, and structured waits add nothing
// to the first load. The freeform limit lives with the answer model, `questions.ts`.)

// ---- Attachments (phase 13, manifest feature `attachments`) -------------------

export const ATTACHMENTS_FEATURE = "attachments";
/** The upload route (`PUT`, raw body) and the download route (`GET`, bearer header). */
export const PATH_ATTACHMENTS = "/api/v1/attachments";
export type AttachmentId = string; // att_…
export type CommentId = string; // cmt_…

/** A file attached to an item or to one of its comments. The blob key is never on the wire. */
export interface Attachment {
  id: AttachmentId;
  board_id: BoardId;
  item_id: ItemId;
  /** Absent when attached to the item itself. */
  comment_id?: CommentId;
  /** Sanitised by the daemon; agent-written text all the same. */
  name: string;
  path?: string;
  size: number;
  /** As stored (sniffed by the daemon), never the name's extension. */
  content_type: string;
  sha256: string;
  uploader: AgentRef;
  created_at: Timestamp;
}

export function attachmentPath(file: Attachment, paths?: boolean): string | undefined {
  if (paths && typeof file.path === "string" && file.path.includes("/")) return file.path;
}

/** `PUT /api/v1/attachments`'s result (inside the usual `{ ok, result }` envelope). */
export interface AttachmentWritten {
  attachment: Attachment;
  cursor: Cursor;
  replayed: boolean;
}

/** What an upload names: the `X-Board-*` headers of the upload route. */
export interface UploadMeta {
  /** An item ref (id, `board#number`, key). */
  item: string;
  comment?: CommentId;
  /** Sent percent-encoded; the daemon sanitises it. */
  name: string;
  /** Absent: the file's own type, if any. */
  content_type?: string;
  /** Absent: a fresh key per upload. */
  idempotency_key?: string;
  /** An agent ref, or null for "must be unowned" (`none`). */
  if_owner?: string | null;
  /** Expected board id (`X-Board-If-Board`). */
  if_board?: BoardId;
}

/** The daemon's configured limits (manifest `limits`, absent before the feature). */
export interface ManifestLimits {
  attachment_max_bytes?: number;
  attachment_board_quota_bytes?: number;
  presence_window_secs?: number;
}

// ---- Handshake ---------------------------------------------------------

export interface Manifest {
  methods: string[];
  features: string[];
  events: string[];
  limits?: ManifestLimits & Record<string, unknown>;
}

export interface Welcome {
  protocol: number;
  version: string;
  build: string;
  store_id: StoreId;
  /** The authenticated agent: present whenever hello carried a token. */
  agent?: Agent;
  manifest: Manifest;
  cursor: Cursor;
}

// ---- Errors --------------------------------------------------------------

export type ErrorCode =
  | "invalid_request"
  | "unauthorized"
  | "forbidden"
  | "not_found"
  | "conflict"
  | "snapshot_required"
  | "unsupported"
  | "unavailable"
  | "internal"
  | "unknown";

export interface ErrorBody {
  code: ErrorCode;
  message: string;
  /**
   * For `conflict`: `{ reason, current_version?, owner?, board?, count?, … }`
   * (`owner_only` carries `owner`, null when unowned). For `forbidden`:
   * `{ reason: "admin_required", board }` when only a board admin may do it,
   * `{ reason: "attachment_removal", board }` when only the uploader, the
   * item's owner or a board admin may remove an attachment.
   */
  details?: { reason?: string; current_version?: number; [key: string]: unknown };
  retryable: boolean;
}

/** Items carry `fields` and `status_category`; `find_items` searches by field, link, owner, subscriber or category. */
export const ITEM_FIELDS_FEATURE = "item.fields";

/**
 * `get_unified_column`: one status category's tasks across boards, ordered by
 * priority, board slug, status position and rank, keyset-paged.
 */
export const UNIFIED_COLUMN_FEATURE = "board.unified_column";

/** `find_items` takes `title` (case-insensitive substring), `kind` and `prefer_board`. */
export const TITLE_SEARCH_FEATURE = "item.title_search";

// ---- Ownership guards (manifest feature `item.owner_guard`) ----------------

export const OWNER_GUARD_FEATURE = "item.owner_guard";

/**
 * The `if_owner` precondition on item mutations: absent = no check, null =
 * the item must be unowned, an agent (`{ id, name }`, as the item or a
 * conflict names it) = it must be owned by that agent. A mismatch is
 * `conflict/owner_mismatch` with the current `owner` in the details (absent
 * or null when unowned).
 */
export type IfOwner = AgentRef | null;

/** Conflict reasons of the ownership guards; `already_owned` and `owner_mismatch` carry `owner`. */
export type OwnershipConflict = "already_owned" | "owner_mismatch" | "item_done";

/**
 * Adding the dependency would close a cycle (a self-edge included):
 * `conflict { reason: "dependency_cycle", dependency: <its task id> }`.
 */
export type DependencyConflict = "dependency_cycle";

/**
 * Board-role refusals (`board.roles`): `owner_only` (the move policy is
 * `owner`; `owner` is the item's current owner, null when unowned) and
 * `last_admin` (`board`). A non-admin's admin-only write is `forbidden`
 * with `details.reason` `admin_required`.
 */
export type RoleConflict = "owner_only" | "last_admin";

/**
 * `move_item_board`'s new refusal (phase 17): the target has no task status
 * in the task's category, and no `status` was given (`category` in the
 * details). Its other refusals reuse `has_children`, `key_exists`,
 * `quota_exceeded`, `version_mismatch` and `owner_mismatch`.
 */
export type MoveBoardConflict = "no_status_in_category";
export const ADMIN_REQUIRED = "admin_required";

/** `member_role_changed` data; `auto` marks the promotion when the last admin is disabled or expires. */
export interface MemberRoleChanged {
  board_id: BoardId;
  agent: AgentRef;
  role: BoardRole;
  previous_role?: BoardRole;
  auto?: boolean;
}

// ---- Owner activity (manifest feature `item.owner_activity`) -------------

export const OWNER_ACTIVITY_FEATURE = "item.owner_activity";

/**
 * `owner_activity` event data: the owner showed activity at `at` without a
 * version bump (a heartbeat or an owner's comment). Liveness, not a change:
 * never a history entry. Applies to a card only when newer (by seq) than
 * what the card was last updated from and `owner` is still its owner.
 */
export interface OwnerActivity {
  item_id: ItemId;
  owner: AgentRef;
  at: Timestamp;
}

// ---- Positions -------------------------------------------------------------

export type Position = "top" | "bottom" | { before: string } | { after: string };

// ---- Methods ----------------------------------------------------------------

/** A write's answer that carries no object: where the store is after it. */
export interface MutationAck {
  cursor: Cursor;
  replayed: boolean;
  inbox_cursor?: Cursor;
}

export type ItemQuery = ({ all_boards: true; boards?: never } | { boards: string[]; all_boards?: never }) & {
  kind: ItemKind;
  filter: string;
  order: string;
  limit?: number;
  after?: PageToken;
  group_by?: "status_category" | "board";
  group?: string;
};

export interface Paged<T> {
  items: T[];
  next?: PageToken;
  cursor: Cursor;
}

/** One status group in a grouped `query_items` response. */
export interface QueryGroup {
  key: string;
  name?: string;
  total: number;
  items?: ItemCard[];
  next?: PageToken;
}

export interface ItemGroup extends QueryGroup {
  sub_groups?: ItemGroup[];
}

export interface QueryItemsPage extends Paged<ItemCard> {
  groups?: ItemGroup[];
  groups_truncated?: boolean;
  today?: string;
}

/** A grouped `query_items` response (when `group_by` is given). */
export interface QueryGroupsPage extends QueryItemsPage {
  groups: ItemGroup[];
}

/** One value in a `facet_counts` response. */
export interface FacetValue {
  key: string;
  name?: string;
  count: number;
}

/** `facet_counts` response (manifest feature `query`). */
export interface FacetResult {
  values: FacetValue[];
  total: number;
  hidden_by_filters: number;
  truncated?: boolean;
  cursor?: string;
}

/** `parse_filter` response. */
export interface ParseFilterResult {
  canonical: string;
  filter: unknown;
  classes: string[];
  /** Resolved filter structure when a board scope is given; cast to `ResolvedFilter` for `live.ts`. */
  resolved?: unknown;
}

export type QueryItemsParams =
  | ItemQuery
  | { all_boards: true; kind: ItemKind; filter?: string; order?: string; limit?: number; after?: PageToken; group_by?: "status" | "status_category"; group?: string }
  | { boards: string[]; kind: ItemKind; filter?: string; order?: string; limit?: number; after?: PageToken; group_by?: "status" | "status_category"; group?: string; today?: string };

export interface BoardColumn {
  status: Status;
  items: ItemCard[];
  total: number;
  next?: PageToken;
}

export interface BoardView {
  board: Board;
  columns: BoardColumn[];
  /** The board's label catalog; absent when empty. */
  labels?: Label[];
  cursor: Cursor;
  /**
   * The signed-in viewer's role on this board; absent when not a member or
   * when the daemon did not populate the field (fall back to `list_members`).
   */
  viewer_role?: BoardRole;
}

export interface BoardInfo {
  board: Board;
  task_statuses: Status[];
  project_statuses: Status[];
  /**
   * The board's former slugs, which keep old links resolving
   * (manifest feature `board.alias_release`), sorted by the daemon;
   * absent when none.
   */
  aliases?: string[];
  cursor: Cursor;
}

/** `create_status` / `update_status` answers. */
export interface StatusWritten {
  status: Status;
  cursor: Cursor;
  replayed: boolean;
}

/** `create_label` / `update_label` answers. */
export interface LabelWritten {
  label: Label;
  cursor: Cursor;
  replayed: boolean;
}

export interface ItemWritten extends MentionOutcome {
  item: ItemCard;
  created: boolean;
  cursor: Cursor;
  replayed: boolean;
  /** A move, claim or release that reopened a former duplicate (phase 16). */
  cleared_relation?: ClearedRelation;
}

export interface ListItemsParams {
  board: string;
  kind: ItemKind;
  status?: string;
  project?: string;
  label?: string;
  /** Tasks carrying this reference (`owner/repo#123` or a GitHub PR URL). */
  pull_request?: string;
  /** Tasks with any reference in `owner/repo`. */
  repo?: string;
  /** Tasks only: `true` those with open dependencies, `false` those without. */
  blocked?: boolean;
  /** Items carrying every one of these exact `key=value` fields (at most 8). */
  field?: string[];
  /** Only child tasks of this task (an id, a number or a ref): its sub-tasks. */
  parent?: string;
  limit?: number;
  after?: PageToken;
}

/**
 * `find_items`' search criteria (manifest feature `item.fields`): every one
 * given must hold, at least one is given, and none is combined with a
 * pull-request selector.
 */
export interface ItemSearchParams {
  /** Exact `key=value` fields, all required. */
  field?: string[];
  /** An exact `kind=target` link. */
  link?: string;
  /** An agent (`@name` or id) owning the item. */
  owner?: string;
  /** An agent (`@name` or id) subscribed to the item. */
  subscriber?: string;
  /** An agent (`@name` or id) with a current mention in the item (manifest feature `mentions`). */
  mentioned?: string;
  category?: Exclude<StatusCategory, "unknown">;
  /** An agent (`@name` or id) the item is waiting on (manifest feature `item.waiting`). */
  waiting_on?: string;
  /** Title contains this text, ignoring case, 1 to 256 characters (manifest feature `item.title_search`); rank order only. */
  title?: string;
}

type NoSearch = { [K in keyof ItemSearchParams]?: never };

/** `find_items` across every board: one pull-request selector, or search criteria. */
export type FindItemsParams = (
  | ({ pull_request: string; repo?: never } & NoSearch)
  | ({ repo: string; pull_request?: never } & NoSearch)
  | (ItemSearchParams & { pull_request?: never; repo?: never })
) & {
  /** Only items of this kind (manifest feature `item.title_search`). */
  kind?: ItemKind;
  /** This board's matches first, then the others' (manifest feature `item.title_search`). */
  prefer_board?: string;
  limit?: number;
  after?: PageToken;
};

export interface MoveItemParams {
  item: string;
  /** Expected kind, checked by the daemon after an idempotent replay. */
  kind?: ItemKind;
  to: { status: string; position?: Position };
  if_version?: number;
  if_status?: string;
  /** Why the item moved (markdown, at most 4 KiB): kept in the status-change event. */
  message?: string;
}

export interface UpdateItemParams {
  item: string;
  /** Points on the board's scale, or null to clear (`item.estimate`). */
  estimate?: number | null;
  /** A date `YYYY-MM-DD`, or null to clear (`item.due`). */
  due?: string | null;
  /** Mentions in it are parsed by the daemon (the text is sent as typed). */
  title?: string;
  description?: string;
  add_links?: Link[];
  remove_links?: Link[];
  /** Either form; the daemon canonicalizes. Removals apply before additions. */
  add_pull_requests?: string[];
  remove_pull_requests?: string[];
  /**
   * Item refs (a task id or `<board-slug>#<number>`) of tasks on the same
   * board, or on any board with `task.cross_board_dependencies`. Adding an
   * edge that exists, or removing one that does not, is a no-op; a cycle is
   * `conflict/dependency_cycle`.
   */
  add_dependencies?: string[];
  remove_dependencies?: string[];
  /** Fields to add or overwrite (`key → value`). */
  set_fields?: Record<string, string>;
  /** Field keys to remove (an absent key is a no-op); never a key also in `set_fields`. */
  unset_fields?: string[];
  priority?: Priority;
  /** Label refs (`lbl_…` or a name, case-insensitive) to add; a second label of a group replaces the first. */
  add_labels?: string[];
  remove_labels?: string[];
  /** Creates unknown label names (ungrouped, no color) in the same write. */
  create_missing?: boolean;
  /** A project (item ref) for a task; null detaches it. */
  project?: string | null;
  /** A parent task (item ref); null detaches it. */
  parent?: string | null;
  if_version?: number;
}

/** `create_item`, as far as the UI and its tests use it. */
export interface CreateItemParams {
  board: string;
  kind: ItemKind;
  title: string;
  /** Markdown; mentions in it are parsed by the daemon. */
  description?: string;
  /** A status id (or name); absent: the kind's default. */
  status?: string;
  position?: Position;
  /** An agent id or name; absent: unowned. */
  owner?: string;
  subscribers?: string[];
  /** Label ids (or names). */
  labels?: string[];
  priority?: Priority;
  /** Tasks only: the parent task's id or ref (a sub-task). */
  parent?: string;
  /** Tasks only: the project's id or ref. */
  project?: string;
  /** Tasks only: item refs of its dependencies (any board with `task.cross_board_dependencies`, else this board). */
  dependencies?: string[];
  /** Free-form fields (at most 32). */
  fields?: Record<string, string>;
}

export interface CommentWritten extends MentionOutcome {
  comment: Comment;
  comment_count: number;
  cursor: Cursor;
  replayed: boolean;
}

// ---- Inbox -------------------------------------------------------------------

export type MessageId = string; // msg_…
export type MessageKind = "direct" | "notification" | "unknown";
export type Topic =
  | "comment"
  | "status"
  | "owner"
  | "subscribe"
  | "board_joined"
  | "instructions_changed"
  | "deps_cleared"
  | "waiting_on"
  | "overflow"
  /** Someone mentioned the recipient (`ref`: the item, and the comment for one). */
  | "mentioned"
  /** A task was marked as a duplicate (its owner and subscribers, the canonical's owner). */
  | "duplicate"
  /** A task moved to another board (its owner and subscribers; manifest feature `item.move_board`). */
  | "board"
  /** An administrator removed the recipient from a board. */
  | "member_removed"
  | "unknown";

/** What a message is about; every field is optional. */
export interface MessageRef {
  board?: BoardId;
  item?: ItemId;
  comment?: string;
  seq?: number;
  instruction_version?: number;
}

/** A message without its body: lists and `message_received` carry this. */
export interface MessageSummary {
  id: MessageId;
  recipient: AgentId;
  thread?: MessageId;
  /** An agent id, or the literal `system` for notifications. */
  sender: AgentId | "system";
  kind: MessageKind;
  topic?: Topic;
  subject?: string;
  ref?: MessageRef;
  created_at: Timestamp;
  /** Unread while absent. */
  read_at?: Timestamp;
}

/** A full message, as `read_messages` returns it. */
export interface Message extends MessageSummary {
  /** Markdown written by another agent: untrusted, shown as plain text. */
  body: string;
  /** The referenced instruction revision (`board_joined`, `instructions_changed`). */
  instructions?: string;
}

export interface InboxCounts {
  unread: number;
  by_topic?: Record<string, number>;
}

export interface ListInboxParams {
  unread_only?: boolean;
  topic?: Topic;
  board?: string;
  sender?: string;
  limit?: number;
  after?: PageToken;
}

/** One event of the signed-in agent's private inbox stream (no actor, no board). */
export interface InboxEventEnvelope {
  /** A private cursor: `<store_id>.<per-recipient seq>.<tag>`. */
  cursor: Cursor;
  seq: number;
  at: Timestamp;
  kind: string;
  data: unknown;
}

// ---- Activity history (phase 01, manifest feature `activity`) ----------------
//
// The contract is "History and comments" in docs/ARCHITECTURE.md.
// Every reference in `changes` carries its display at the time, so renamed or
// deleted things still render. Events written before the phase carry no
// `changes` and render as before. The decoders in `history.ts` read these
// defensively (an unknown field or a malformed entry is skipped, never thrown).

/** A status as it was when the event was written. */
export interface StatusSnapshot {
  id: StatusId;
  name: string;
  category: StatusCategory;
}

/** A label as it was when the event was written. */
export interface LabelSnapshot {
  id: LabelId;
  name: string;
  color?: string;
}

/** A project, parent task, dependency or dependent as it was when the event was written. */
export interface ItemSnapshot {
  id: ItemId;
  number: number;
  title: string;
  /** Its board, present only when it is not the board of the item the event is about. */
  board?: BoardRef;
}

/**
 * One recorded change of an item mutation (`item_updated.changes`, and
 * `item_created.changes` for initial values). Scalars are `{field, from, to}`
 * (a side absent when it was or became empty), the description is a revision
 * pointer (no text in the event), sets are `{field, added, removed}`.
 * Reading: `owner` is accepted too (the hand-off events carry their own
 * `previous_owner` and `reason`), and a link is accepted as its canonical
 * `kind=target` string or as a `Link` object.
 */
export type ItemChange =
  | { field: "status"; from?: StatusSnapshot; to?: StatusSnapshot }
  | { field: "priority"; from?: Priority; to?: Priority }
  | { field: "estimate"; from?: number | null; to?: number | null }
  | { field: "due"; from?: string | null; to?: string | null }
  | { field: "title"; from?: string; to?: string }
  | { field: "project_id"; from?: ItemSnapshot; to?: ItemSnapshot }
  | { field: "milestone_id"; from?: MilestoneId | null; to?: MilestoneId | null }
  | { field: "parent_id"; from?: ItemSnapshot; to?: ItemSnapshot }
  | { field: "owner"; from?: AgentRef; to?: AgentRef }
  | { field: "description"; revision: number }
  | { field: "labels"; added?: LabelSnapshot[]; removed?: LabelSnapshot[] }
  | { field: "pull_requests"; added?: string[]; removed?: string[] }
  | { field: "links"; added?: Array<string | Link>; removed?: Array<string | Link> }
  | { field: "subscribers"; added?: AgentRef[]; removed?: AgentRef[] }
  | { field: "dependencies"; added?: ItemSnapshot[]; removed?: ItemSnapshot[] }
  /**
   * The tasks that started or stopped depending on this one (manifest
   * feature `task.cross_board_dependencies`), on the dependency's own
   * `item_updated { fields: ["dependents"] }`.
   */
  | { field: "dependents"; added?: ItemSnapshot[]; removed?: ItemSnapshot[] }
  /**
   * A wait set (`from` absent, or the previous wait on a re-ask) or cleared
   * (`to` absent; `comment` is the answering comment on an auto-clear).
   */
  | { field: "waiting_on"; from?: WaitingSnapshot; to?: WaitingSnapshot; comment?: string; answers?: ResolvedWaitAnswer[]; targetExpired?: boolean }
  /** Fields set (`from` absent for a new key) or unset (with the value they had). */
  | { field: "fields"; set?: Record<string, FieldValueChange>; unset?: Record<string, string> }
  /** A subscription added (`from` absent), changed, or removed (`to` absent). */
  | { field: "subscription_level"; agent: AgentRef; from?: SubscriptionLevel; to?: SubscriptionLevel }
  /** Mentions added to or removed from one source (`item_created`, `item_updated`, `comment_added`). */
  | { field: "mentions"; source: MentionSource; added?: AgentRef[]; removed?: AgentRef[] }
  /**
   * The item's own relation change, riding in its move or release event
   * (phase 16): a mark adds `duplicates`, a reopening removes it. `repointed`
   * lists the dependency edges a mark moved to the canonical.
   */
  | { field: "relations"; added?: Relation[]; removed?: Relation[]; repointed?: RelatedItem[] }
  /** The task moved to another board (`item_board_changed`, phase 17): where it was and where it went. */
  | { field: "board"; from: BoardPlace; to: BoardPlace };

/** One field's change in an item's history. */
export interface FieldValueChange {
  from?: string;
  to: string;
}

/** A wait as it was when the event was written. */
export type ReplacedWait = { wait_id: WaitId; question_preview: string };
export type WaitEntry = ReplacedWait & { agent: AgentRef; asker?: AgentRef; since: Timestamp; question_count?: number; question_truncated?: boolean };
export const waitText = (card?: ItemCard, wait?: WaitEntry) =>
  !wait || wait.wait_id === card?.wait_id ? card?.waiting_question : wait.question_truncated ? undefined : wait.question_preview;

export const recipients = (card?: ItemCard | null): AgentRef[] =>
  Array.isArray(card?.waits) && card.waits.length ? card.waits.map((wait) => wait?.agent) : card?.waiting_on ? [card.waiting_on] : [];

export const recipientIds = (card?: ItemCard | null): string[] => recipients(card).map((agent) => agent?.id);

export interface WaitingSnapshot {
  agent: AgentRef;
  question: string;
  /** A structured wait's group id and questions, and who asked (`wait.questions`). */
  wait_id?: WaitId;
  questions?: WaitQuestion[];
  asker?: AgentRef;
}

/** The manifest feature behind waiting on someone (card fields, `set_waiting`, `clear_waiting`, `find_items.waiting_on`). */
export const WAITING_FEATURE = "item.waiting";
export const WAITING_ORDER_FEATURE = "query.waiting_order";

/** A waiting question's limit in bytes (UTF-8, after trimming), as the daemon enforces it. */
export const MAX_WAITING_QUESTION = 2048;

/** Why an item changed hands (`item_claimed`, `item_released`, `owner_changed`). */
export type HandoffReason = "assigned" | "claimed" | "released" | "stolen" | "reopened" | "agent_disabled" | "marked_duplicate" | "member_removed" | "unknown";

/** `activity` kind groups (the daemon maps each to event kinds). */
export type ActivityKind = "handoff" | "status" | "edits" | "comments" | "subscribers" | "deps" | "waiting" | "fields" | "mentions" | "attachments" | "relations";

/** `activity` requires one scope. The `activity.filters` feature adds `all_boards` and the three optional filters. */
export type ActivityParams = (
  | { board: string; project?: never; item?: never; all_boards?: never }
  | { project: string; board?: never; item?: never; all_boards?: never }
  | { item: string; board?: never; project?: never; all_boards?: never }
  | { all_boards: true; board?: never; project?: never; item?: never }
) & {
  source?: string;
  boards?: string[];
  projects?: string[];
  kinds?: ActivityKind[];
  /** A board cursor, or Unix milliseconds. */
  since?: Cursor | Timestamp;
  limit?: number;
  after?: PageToken;
};

/**
 * `get_description_revision`: one stored revision, with the previous
 * revision's text for a diff (`previous_text`, absent for the first one).
 * The daemon answers it flat; a wrapped `{ revision: {…}, previous?: {…} }`
 * answer is read too (`readDescriptionRevision` in `itemController.ts`).
 */
export interface DescriptionRevision {
  item?: ItemId;
  revision: number;
  text: string;
  author?: AgentRef;
  at?: Timestamp;
  previous_text?: string;
}

export type DescriptionRevisionResult =
  | DescriptionRevision
  | { revision: DescriptionRevision; previous?: { text: string }; previous_text?: string; cursor?: Cursor };

/** Method name → params and result. Only what the UI calls is listed. */
export interface Methods {
  /** `member: true`: only the caller's boards (with the move dialog's `MEMBER_BOARDS_FEATURE`). */
  list_boards: { params: { limit?: number; after?: PageToken; member?: boolean }; result: Paged<BoardSummary> };
  get_board: { params: { board: string }; result: BoardInfo };
  get_board_order: { params: Record<string, never>; result: { ids: BoardId[]; revision: number } };
  set_board_order: { params: { ids: BoardId[]; if_revision: number }; result: { revision: number } };
  get_board_view: { params: { board: string; kind: ItemKind; per_status?: number }; result: BoardView };
  join_board: { params: { board: string }; result: BoardInfo & { replayed: boolean } };
  list_members: { params: { board: string; limit?: number; after?: PageToken }; result: Paged<Member> };
  add_member: {
    params: { board: string; agent: string; role?: Exclude<BoardRole, "unknown"> };
    result: { member: Member; cursor: Cursor; replayed: boolean };
  };
  remove_member: {
    params: { board: string; agent: string };
    result: { cursor: Cursor; replayed: boolean; inbox_cursor?: Cursor };
  };
  list_items: { params: ListItemsParams; result: Paged<ItemCard> };
  /** Items across every board, ordered by `(board_id, number)`. */
  find_items: { params: FindItemsParams; result: Paged<ItemCard> };
  favorite: { params: { item: string }; result: MutationAck };
  unfavorite: { params: { item: string }; result: MutationAck };
  list_favorites: {
    params: { item: ItemId; after?: never; limit?: never } | { item?: never; after?: PageToken; limit?: number };
    result: { items: ItemId[]; next?: PageToken; inbox_cursor: Cursor };
  };
  query_items: { params: QueryItemsParams; result: QueryItemsPage };
  /** Per-property counts under the other active filters (manifest feature `query`). */
  facet_counts: { params: { boards?: string[]; all_boards?: boolean; kind: ItemKind; filter?: string; property: string }; result: FacetResult };
  /** Parses and resolves a filter expression; returns its canonical form and resolved structure. */
  parse_filter: { params: { text: string; boards?: string[]; all_boards?: boolean }; result: ParseFilterResult };
  /** One category's tasks across boards (all when `boards` is omitted), in the unified order; `limit` 1 to 200, default 50. */
  get_unified_column: {
    params: { category: Exclude<StatusCategory, "unknown">; boards?: string[]; limit?: number; after?: PageToken };
    result: Paged<ItemCard>;
  };
  /** The item detail flattens every card field; the board store keeps only the card's. */
  get_item: { params: { item: string }; result: { item: ItemDetail; cursor: Cursor } };
  resolve_items: { params: { refs: string[] }; result: { items: ResolvedRef[]; cursor: Cursor } };
  create_item: { params: CreateItemParams; result: ItemWritten };
  move_item: { params: MoveItemParams; result: ItemWritten };
  update_item: { params: UpdateItemParams; result: ItemWritten };
  list_project_milestones: {
    params: { project: string };
    result: { milestones: MilestoneRow[]; unassigned: MilestoneCounts; cursor: Cursor };
  };
  set_task_milestone: {
    params: { task: string; project: string; milestone?: MilestoneId | null; if_version?: number };
    result: ItemWritten;
  };
  /**
   * Absent `owner` clears it. Another agent's item is refused with
   * `conflict/already_owned` (its `owner` in the details) unless `steal`
   * (manifest feature `item.owner_guard`); clearing it is a release and needs
   * `steal` too.
   */
  set_owner: { params: { item: string; owner?: string; steal?: boolean; if_owner?: IfOwner; if_version?: number }; result: ItemWritten };
  /** New subscribers get `level` (default `status`); a current one changes to `level` when it is given. */
  add_subscribers: { params: { item: string; agents: string[]; level?: SubscriptionLevel; if_version?: number }; result: ItemWritten };
  /**
   * Changes a current subscriber's level (`agent` defaults to the caller);
   * `not_found` when it does not subscribe. The same level changes nothing.
   */
  /**
   * Asks `agent` (who must be active; not the caller) a question about the
   * item: changing the recipient of your own wait requires `replace`.
   * A comment by that agent clears it.
   */
  set_waiting: { params: { item: string; agent: string; question: string; replace?: boolean; if_version?: number; if_owner?: IfOwner }; result: ItemWritten & { replaced_wait?: ReplacedWait } };
  /**
   * Answers a structured wait in one write: every question answered, one
   * structured comment, the wait cleared. `wait` guards against a replaced
   * group: a cleared or replaced wait refuses with `conflict/wait_cleared`.
   */
  answer_wait: { params: { item: string; wait?: WaitId; answers: WaitAnswer[]; if_version?: number }; result: AnswerWaitWritten };
  /** Clears the wait; no change when the item is not waiting. */
  clear_waiting: { params: { item: string; wait?: string; if_version?: number; if_owner?: IfOwner; force?: boolean }; result: ItemWritten };
  set_subscription_level: { params: { item: string; agent?: string; level: SubscriptionLevel; if_version?: number; if_owner?: IfOwner }; result: ItemWritten };
  remove_subscribers: { params: { item: string; agents: string[]; if_version?: number }; result: ItemWritten };
  /** The item's events in sequence order (oldest first, or newest first with `newest_first`, feature `list.newest_first`). */
  item_history: { params: { item: string; limit?: number; after?: PageToken; since?: Cursor | Timestamp; newest_first?: boolean }; result: Paged<EventEnvelope> };
  /** Activity events in the selected scope, newest first (manifest feature `activity`). */
  activity: { params: ActivityParams; result: Paged<EventEnvelope> };
  get_description_revision: { params: { item: string; revision: number }; result: DescriptionRevisionResult };
  /** Removes every stored revision but the current text; logged as an event. */
  purge_description_revisions: { params: { item: string }; result: { purged?: number; cursor: Cursor; replayed?: boolean } };
  /** Comments in creation order (oldest first, or newest first with `newest_first`, feature `list.newest_first`). */
  list_comments: { params: { item: string; limit?: number; after?: PageToken; newest_first?: boolean }; result: Paged<Comment> };
  /** `reply_to` (manifest feature `comment.threads`) names a root comment of the same item; a reply to a reply is `invalid_request`. */
  add_comment: { params: { item: string; body: string; kind?: "comment" | "progress"; reply_to?: string; if_version?: number; clear_wait?: WaitId }; result: CommentWritten };
  /** One thread's replies in creation order, paged forward (`comment.threads`). */
  list_thread: { params: { root: string; limit?: number; after?: PageToken }; result: Paged<Comment> };
  /** Resolves a thread, optionally with a reply of it as the answer; a resolved thread stays as it is (`comment.threads`). */
  resolve_thread: { params: { root: string; answer?: string }; result: MutationAck };
  /** Reopens a resolved thread; an open thread stays as it is (`comment.threads`). */
  reopen_thread: { params: { root: string }; result: MutationAck };
  /**
   * With `board.roles`, changing `instructions` or `move_policy` needs a
   * board admin (`forbidden/admin_required`). `slug`, `name` and
   * `description` need an admin too from the daemon;
   * an older daemon lets any member change them (the settings page offers
   * them only to admins either way). A new `slug` must be free: not another
   * board's slug, nor another board's former slug (`conflict/slug_reserved`,
   * naming that board). With `board.slug_aliases` the old slug keeps
   * resolving to this board (links, CLI refs, `old#12`) and stays reserved
   * for it until the board is deleted; an older daemon lets it stop
   * resolving.
   */
  update_board: {
    params: {
      board: string;
      slug?: string;
      name?: string;
      description?: string;
      instructions?: string;
      /** Adds a paragraph after the current instructions, in the daemon's write (`board.instructions_edit`); not with `instructions`. */
      append_instructions?: string;
      /** Refused with `conflict/instructions_version_mismatch` (`current_version`) unless the instructions are at this version (`board.instructions_edit`). */
      if_instructions_version?: number;
      move_policy?: Exclude<MovePolicy, "unknown">;
      /** Admins only (`item.estimate`); stored estimates do not change. */
      estimate_scale?: Exclude<EstimateScale, "unknown">;
      icon?: string | null;
      color?: string | null;
      /** The expected appearance, including defaults (`board.appearance_guard`). */
      if_appearance?: Pick<Board, "icon" | "color">;
    };
    result: BoardInfo & { replayed: boolean };
  };
  /**
   * Admin-only (manifest feature `board.alias_release`): frees one of the
   * board's former slugs (`not_found` when it isn't the board's); old links
   * through it stop resolving and any board may take it. A rename that would
   * keep more than 32 is `conflict/too_many_aliases { limit }`.
   */
  release_board_alias: { params: { board: string; alias: string }; result: { aliases?: string[]; cursor: Cursor; replayed: boolean } };
  /** Admin-only with `board.roles`; deletes every item, status and label of the board. */
  delete_board: { params: { board: string }; result: { deleted: number; cursor: Cursor; replayed: boolean } };
  /** Admin-only (also the next four). At most 32 ordinary statuses per kind (`invalid_request`). */
  create_status: { params: { board: string; kind: ItemKind; name: string; category: StatusCategory; color?: string; after?: string }; result: StatusWritten };
  /** `color: null` clears it. The Duplicate status cannot be recategorised (`conflict/duplicate_status`). */
  update_status: { params: { board: string; kind: ItemKind; status: string; name?: string; category?: StatusCategory; color?: string | null }; result: StatusWritten };
  /** `order` is every status of the kind (the Duplicate one included), in the new order. */
  reorder_statuses: { params: { board: string; kind: ItemKind; order: string[] }; result: { statuses: Status[]; cursor: Cursor; replayed: boolean } };
  /** `move_to` is required when the status holds items; the Duplicate status cannot be deleted. */
  delete_status: { params: { board: string; kind: ItemKind; status: string; move_to?: string }; result: { moved: number; cursor: Cursor; replayed: boolean } };
  /** Label writes need membership; `group` is another label (id or name), `null` clears it on update. */
  /** The board's label catalog, keyset-paged (at most 500 labels per board). */
  list_labels: { params: { board: string; limit?: number; after?: PageToken }; result: Paged<Label> };
  create_label: { params: { board: string; name: string; color?: string; description?: string; group?: string; applies_to?: Exclude<LabelAppliesTo, "unknown"> }; result: LabelWritten };
  update_label: {
    params: { board: string; label: string; name?: string; color?: string | null; description?: string | null; group?: string | null; applies_to?: Exclude<LabelAppliesTo, "unknown"> };
    result: LabelWritten;
  };
  /** Removes the label from every item carrying it (an `item_updated` each), then `label_deleted`. */
  delete_label: { params: { board: string; label: string }; result: { cursor: Cursor; replayed: boolean } };
  /** Admin-only (manifest feature `board.roles`); setting the current role is a no-op. */
  set_member_role: {
    params: { board: string; agent: string; role: Exclude<BoardRole, "unknown"> };
    result: { member: Member; cursor: Cursor; replayed?: boolean };
  };
  /** Current mentions of an agent (default: the caller), newest first (manifest feature `mentions`). */
  mentions_of: { params: { agent?: string; limit?: number; after?: PageToken }; result: Paged<MentionOf> };
  get_agent: { params: { agent: string }; result: { agent: Agent } };
  list_agents: { params: { limit?: number; after?: PageToken; presence?: Exclude<PresenceState, "unknown">[]; board?: string; parent?: string }; result: Paged<Agent> };
  /** 1–200 distinct ids; unknown ids are omitted (manifest feature `presence`). */
  get_presence: { params: { agents: AgentId[] }; result: PresenceResult };
  list_inbox: { params: ListInboxParams; result: Paged<MessageSummary> };
  read_messages: {
    params: { ids: MessageId[] };
    result: { messages: Message[]; cursor: Cursor; inbox_cursor?: Cursor; replayed: boolean };
  };
  mark_read: {
    params: { ids: MessageId[] } | { all: true };
    result: { ids: MessageId[]; cursor: Cursor; inbox_cursor?: Cursor; replayed: boolean };
  };
  inbox_counts: { params: Record<string, never>; result: InboxCounts };
  inbox_after: { params: { after: Cursor; limit: number }; result: { events: InboxEventEnvelope[]; cursor: Cursor } };
  events_after: { params: { after: Cursor; boards: BoardId[]; limit: number; budgeted: true }; result: { events: EventEnvelope[]; cursor: Cursor; has_more?: boolean; snapshot_required?: boolean } };
  /** With `comment` absent: the item's own attachments and its comments', ordered by id (upload order). */
  list_attachments: { params: { item: string; comment?: CommentId; limit?: number; after?: PageToken }; result: Paged<Attachment> };
  get_attachment: { params: { attachment: AttachmentId }; result: { attachment: Attachment; cursor: Cursor } };
  /** Allowed to the uploader, the item's owner and (phase 10) a board admin; else `forbidden`. */
  delete_attachment: { params: { attachment: AttachmentId; if_owner?: IfOwner }; result: { attachment: Attachment; cursor: Cursor; replayed: boolean } };
  /**
   * Marks `item` a duplicate of `of` (item refs: an id or `<board-slug>#n`),
   * moving it to the board's Duplicate status and releasing its claim
   * (manifest feature `item.relations`). `repoint_deps` moves the edges of
   * its dependents to `of` (same board only, unless the daemon has
   * `task.cross_board_dependencies`).
   */
  mark_duplicate: {
    params: { item: string; of: string; repoint_deps?: boolean; message?: string; if_version?: number; if_status?: string; if_owner?: IfOwner };
    result: MarkDuplicateResult;
  };
  /**
   * Moves a task to another board (manifest feature `item.move_board`): it
   * takes the target's next number, and its old `board#n` keeps resolving.
   * `conflict/no_status_in_category { category }` when the target has no
   * status in the task's category and no `status` is given.
   */
  move_item_board: { params: MoveItemBoardParams; result: MoveItemBoardResult };
  /** Links two tasks as related (either order; relating a related pair changes nothing). */
  relate_items: { params: { a: string; b: string }; result: RelationWritten };
  /** Unlinks two related tasks (either order; a pair that is not related changes nothing). */
  unrelate_items: { params: { a: string; b: string }; result: RelationWritten };
}

export type MethodName = keyof Methods;
export type ParamsOf<M extends MethodName> = Methods[M]["params"];
export type ResultOf<M extends MethodName> = Methods[M]["result"];

/** A typed RPC call; the store and controller depend only on this. */
/** A request's `meta` (beside `method` and `params`). */
export interface RequestMeta {
  /** A retry with the same key and parameters replays the first answer. */
  idempotency_key?: string;
}

export type Rpc = <M extends MethodName>(
  method: M,
  params: ParamsOf<M>,
  /** Aborts the request (the promise then rejects); used when a view is disposed. */
  signal?: AbortSignal,
  meta?: RequestMeta,
) => Promise<ResultOf<M>>;

// ---- Events -----------------------------------------------------------------

/** The stable outer envelope; `data` is decoded per known `kind`. */
export interface EventEnvelope {
  cursor: Cursor;
  seq: number;
  at: Timestamp;
  /** The acting agent; null for the local administrator (the Unix socket without a token). */
  actor: AgentId | null;
  /** The actor's name when the event was written. */
  actor_name: string;
  /** The local administrator made the change on behalf of the recorded actor. */
  via?: string;
  /** The acting agent's parent (a delegate's orchestrator) when the event was written. */
  actor_parent?: AgentId;
  /** The client the write came through (feature `event.surface`): `cli`, `web`, `mcp`, `hook`, `api`. */
  surface?: string;
  board?: BoardId;
  item?: ItemId;
  kind: string;
  data: unknown;
}

/** Store id prefix of a cursor (`dbs_….<seq>.<tag>`). */
export function cursorStoreId(cursor: Cursor): StoreId {
  const dot = cursor.indexOf(".");
  return dot < 0 ? cursor : cursor.slice(0, dot);
}

/** Sequence number of a cursor; 0 when malformed. */
export function cursorSeq(cursor: Cursor): number {
  const parts = cursor.split(".");
  const seq = Number(parts[1]);
  return Number.isSafeInteger(seq) && seq >= 0 ? seq : 0;
}

/** Private scan cursors reserve the high bit outside the durable SQLite sequence. */
export function isPrivateCursor(cursor: Cursor): boolean {
  return Number(cursor.split(".")[1]) >= 2 ** 63;
}
