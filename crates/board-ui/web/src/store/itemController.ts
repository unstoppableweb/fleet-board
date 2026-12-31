// Loads and changes one item for the detail panel: `get_item`, comment and
// history pages, the board's statuses (for names), and the writes the panel
// offers. Events come from the board view's stream (`applyEvent`).
// Framework-agnostic and unit-tested.
import { type AgentRef, type Attachment, type AttachmentWritten, type BoardId, type ClearedRelation, type Comment, type CommentWritten, cursorSeq, cursorStoreId, type DescriptionRevision, type DescriptionRevisionResult, type EventEnvelope, type IfOwner, type ItemCard, type ItemCard as Card, type ItemDetail, type Link, type MarkDuplicateResult, type MentionOutcome, type MethodName, type MoveItemBoardResult, type ParamsOf, type Priority, type RelatedItem, type RelationWritten, type ResultOf, type Rpc, type Status, type StatusCategory, type SubscriptionLevel, type UploadMeta, type WaitAnswer } from "../api/types";
import { errorCode, errorReason, type AttachmentReader } from "../api/client";
import type { ClearWaitTarget } from "./clearWait";
import { ItemStore } from "./item";
import type { ThreadReader } from "./threadReader";
import { readClearedRelation, readRelatedItem, relatedOf } from "../relations";
import { notifyDraftsChanged } from "../navGuard";

export const COMMENT_PAGE = 50;
export const PROJECT_COMMENT_PAGE = 100;
/**
 * Items remembered for the dependency rows (events during a read, and
 * dependencies the item's own events added): a task's dependency limit.
 * Past it, any such event owes one more read.
 */
export const MAX_DEPENDENCY_WATCH = 64;
export const HISTORY_PAGE = 100;
export const PROJECT_HISTORY_PAGE = 200;
export const ATTACHMENT_PAGE = 100;
/** Events held while the item is loading (they are replayed onto it, idempotently). */
export const MAX_PENDING = 2000;
/** Backoff of the recovery read after an overflow whose read failed: 1 s doubling to 30 s. */
const RECOVERY_BASE_MS = 1_000;
const RECOVERY_MAX_MS = 30_000;

/** The upload and download routes (`ApiClient`); only given when the daemon has the `attachments` feature. */
export interface AttachmentTransport {
  upload(meta: UploadMeta, file: Blob, signal?: AbortSignal, beforeSend?: () => void): Promise<AttachmentWritten>;
  download(id: string, signal?: AbortSignal, read?: AttachmentReader): Promise<Blob>;
}

/** A file to upload: a `File` (its name) or a Blob with one. */
export interface UploadFile {
  name: string;
  blob: Blob;
  /** Its idempotency key, kept across sends of this file (absent: a fresh key per upload). */
  key?: string;
}

/** What a multi-file upload did: the files attached, and each failure with its error. */
export interface UploadOutcome {
  attached: Attachment[];
  failed: Array<{ name: string; error: unknown }>;
  discarded?: string;
}

export interface ItemControllerOptions {
  /** Timers, injectable for tests. */
  setTimer?: (fn: () => void, ms: number) => unknown;
  clearTimer?: (handle: unknown) => void;
  /** The attachment routes; absent: the daemon has no `attachments` feature (nothing is listed). */
  attachments?: AttachmentTransport;
  /** Hosted item reads use the same not_found for a missing item and a missing board grant. */
  requiresGrant?: boolean;
  /** The containing board is unavailable, even if the item has not been read again. */
  writesBlocked?: () => boolean;
  /** A viewer can read the item but cannot dispatch writes. */
  readOnly?: () => boolean;
  /** Override page sizes (default: 50/100 for tasks, 100/200 for projects). */
  commentPage?: number;
  historyPage?: number;
}
/** Board events that change a status set's names. */
const STATUS_EVENTS = new Set(["status_created", "status_updated", "status_deleted", "statuses_reordered"]);

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

// In the API client, so first-paint views can use them without this module.
export { errorCode, errorReason };

/**
 * A write refused locally because a reload is pending: until its read
 * answers, the item may be about to change timeline, and nothing may start
 * from the old one.
 */
export class ReloadPendingError extends Error {
  readonly code = "reload_pending";
  constructor() {
    super("the item is refreshing; try again in a moment");
    this.name = "ReloadPendingError";
  }
}

/**
 * A field write refused locally: the field no longer holds the value the
 * edit started from (another write changed or removed it, seen live or on
 * the re-pull after a version conflict). `current` is its value now
 * (undefined when removed); the panel shows it and keeps the draft.
 */
export class FieldChangedError extends Error {
  readonly code = "field_changed";
  constructor(
    readonly key: string,
    readonly current: string | undefined,
  ) {
    super(current === undefined ? `${key} was removed meanwhile` : `${key} changed meanwhile`);
    this.name = "FieldChangedError";
  }
}

/**
 * A revision's text and the previous revision's text ("" for the first
 * one), from the flat answer or a wrapped one.
 */
export function readDescriptionRevision(result: DescriptionRevisionResult): { text: string; previous: string } {
  if (typeof result.revision === "number") {
    const flat = result as DescriptionRevision;
    return { text: flat.text, previous: flat.previous_text ?? "" };
  }
  const wrapped = result as Exclude<DescriptionRevisionResult, DescriptionRevision>;
  return { text: wrapped.revision.text, previous: wrapped.previous?.text ?? wrapped.previous_text ?? wrapped.revision.previous_text ?? "" };
}

/**
 * Whether to offer the description revision purge: the store allows the
 * item's owner (a member or not) and any board member; with board roles
 * (`board.roles`) only a board admin, so a known non-admin (`admin` false)
 * is not offered it. Membership or role unknown (null) offers it too; the
 * daemon decides.
 */
export function canPurgeRevisions(self: string | null, owner: string | undefined, member: boolean | null, admin: boolean | null = null): boolean {
  if (admin === false) return false;
  return member !== false || (self !== null && owner === self);
}

/** The current owner an ownership conflict (`already_owned`, `owner_mismatch`) carries, if any. */
export function conflictOwner(error: unknown): AgentRef | undefined {
  if (!isRecord(error) || !isRecord(error.details)) return undefined;
  const owner = error.details.owner;
  return isRecord(owner) && typeof owner.id === "string" && typeof owner.name === "string" ? { id: owner.id, name: owner.name } : undefined;
}

/**
 * A conflict as prose for a notice (`already owned by @name`), from its
 * reason and details; undefined for errors the caller words itself.
 */
export function conflictText(error: unknown): string | undefined {
  if (errorCode(error) !== "conflict") return undefined;
  const owner = conflictOwner(error);
  switch (errorReason(error)) {
    case "already_owned":
      return owner ? `already owned by @${owner.name}` : "already owned by another agent";
    case "owner_mismatch":
      return owner ? `the owner changed; it is owned by @${owner.name} now` : "the owner changed; it has no owner now";
    case "item_done":
      return "the item is done; reopen it to claim it";
    case "version_mismatch":
      return "the item changed meanwhile";
    case "dependency_cycle":
      return "that would make a dependency cycle";
    case "owner_only":
      // The board's move policy: status changes and releases are the owner's or an admin's.
      return owner ? `only @${owner.name} or a board admin can change its status or release it` : "only a board admin can change the status of unowned items on this board";
    case "duplicate_chain":
      return "that task is itself a duplicate; mark this one a duplicate of its canonical task";
    case "too_many_relations":
      return "that would pass the limit of 64 relations";
    case "mark_duplicate_required":
      return "only Mark as duplicate moves a task to the Duplicate status";
    case "duplicate_status":
      return "the Duplicate status cannot be deleted or recategorized";
    // Moving a task to another board (phase 17).
    case "no_status_in_category": {
      const details = isRecord(error) && isRecord(error.details) ? error.details : {};
      return typeof details.category === "string" ? `that board has no ${details.category} status; pick one` : "that board has no status in this category; pick one";
    }
    case "has_children":
      return "it has child tasks; move them first";
    case "key_exists":
      return "its key is already used on that board";
    case "quota_exceeded":
      return "its files would pass that board's attachment quota";
    case "task_project_changed":
      return "the task's project changed meanwhile";
    default:
      return undefined;
  }
}

/**
 * For a `conflict/dependency_cycle`: the task id it names (the dependency
 * that would close the cycle), "" when it names none; undefined for any
 * other error.
 */
export function cycleDependency(error: unknown): string | undefined {
  if (errorCode(error) !== "conflict" || errorReason(error) !== "dependency_cycle") return undefined;
  const details = isRecord(error) && isRecord(error.details) ? error.details : {};
  return typeof details.dependency === "string" ? details.dependency : "";
}

/** A dependency typed in the panel. */
export interface TypedDependency {
  /** The item ref `update_item` takes: `<board-slug>#12`. */
  ref: string;
  /** The board slug it names: typed (`ops#12`), else the one given for a bare number. */
  slug: string;
  number: number;
}

/**
 * A dependency typed in the panel, `#12` or `12` (a task of the board
 * `slug`) or `ops#12` (a task of the board `ops`), as the item ref
 * `update_item` takes, `<board-slug>#12`; null when it is not one.
 */
export function dependencyRef(input: string, slug: string, addressBoard = slug): TypedDependency | null {
  const match = /^(?:([^\s#]+)#|#)?(\d{1,15})$/.exec(input.trim());
  if (match === null) return null;
  const number = Number(match[2]);
  if (!Number.isSafeInteger(number) || number <= 0) return null;
  const board = match[1] === undefined || match[1] === slug ? addressBoard : match[1];
  return { ref: `${board}#${number}`, slug: board, number };
}

/** The task ids an `item_updated`'s `{field: "dependencies"}` change added. */
function addedDependencies(data: unknown): string[] {
  const changes = isRecord(data) && Array.isArray(data.changes) ? data.changes : [];
  const ids: string[] = [];
  for (const change of changes) {
    if (!isRecord(change) || change.field !== "dependencies" || !Array.isArray(change.added)) continue;
    for (const added of change.added) if (isRecord(added) && typeof added.id === "string") ids.push(added.id);
  }
  return ids;
}

/** What the owner picker asks before taking an item from its owner. */
export interface StealAsk {
  /** The owner the item would be taken from (as last read). */
  from: AgentRef;
  /** Clearing the owner (a release) rather than reassigning. */
  release: boolean;
  /** The item's version the answer applies to (sent as `if_version`). */
  version: number | undefined;
  /** Asked again: the owner or the item changed after an earlier answer. */
  again: boolean;
}

/** Resolves true to take the item from `from`, false to leave it. */
export type ConfirmSteal = (ask: StealAsk) => Promise<boolean>;

/** `done`: the owner is set (or already was); `cancelled`: the user left the item unchanged. */
export type OwnerOutcome = "done" | "cancelled";

/**
 * How many times the owner picker asks before giving up with the last
 * conflict: each ask follows a refusal, so this bounds a race that keeps
 * changing the item under the user.
 */
export const MAX_STEAL_ASKS = 5;

const STEAL_RETRY: ReadonlySet<string> = new Set(["already_owned", "owner_mismatch", "version_mismatch"]);
/** Refusals whose details name the item's current owner (absent = unowned). */
const OWNER_REASONS: ReadonlySet<string> = new Set(["already_owned", "owner_mismatch"]);

export function isNotMember(error: unknown): boolean {
  return errorCode(error) === "conflict" && errorReason(error) === "not_a_member";
}

/**
 * The mention fields of a write's answer (phase 15), or undefined when it
 * carries none (nothing to tell the writer, or an older daemon).
 */
export function mentionOutcome(result: MentionOutcome): MentionOutcome | undefined {
  const out: MentionOutcome = {};
  if (Array.isArray(result.mentioned) && result.mentioned.length > 0) out.mentioned = result.mentioned;
  if (Array.isArray(result.unresolved_mentions) && result.unresolved_mentions.length > 0) out.unresolved_mentions = result.unresolved_mentions;
  if (typeof result.unresolved_omitted === "number" && result.unresolved_omitted > 0) out.unresolved_omitted = result.unresolved_omitted;
  if (Array.isArray(result.not_subscribed) && result.not_subscribed.length > 0) out.not_subscribed = result.not_subscribed;
  if (Array.isArray(result.mention_notices) && result.mention_notices.length > 0) out.mention_notices = result.mention_notices;
  return Object.keys(out).length > 0 ? out : undefined;
}

/** `{ ok: true }`, with the write's mention outcome when it has one. */
function saved(result: MentionOutcome): { ok: true; outcome?: MentionOutcome } {
  const outcome = mentionOutcome(result);
  return outcome === undefined ? { ok: true } : { ok: true, outcome };
}

export type SaveResult =
  | { ok: true; outcome?: MentionOutcome }
  /**
   * Nothing was saved and the held text is now the current one; the draft is
   * the caller's to keep. `changed`: another change won (a version
   * conflict); `reloaded`: the board view reloaded since the edit started.
   */
  | { ok: false; conflict: true; reason: "changed" | "reloaded" }
  | { ok: false; conflict: false; error: unknown };

/** What the description editor starts from: the held text, the version it is as of, and its timeline. */
export interface EditBase {
  text: string;
  version: number;
  /**
   * The controller's timeline when the edit started. A reload adopts a new
   * timeline whose versions may reuse the same numbers for other text, so a
   * base from an older timeline is never sent: the user reviews first.
   */
  timeline: number;
}

/** What the title editor starts from: the card's title, its version and the timeline. */
export interface TitleBase {
  title: string;
  version: number;
  timeline: number;
}

export type Related = Pick<ItemCard, "board_id" | "number" | "title" | "status_id" | "status_category">;

export class ItemController {
  readonly store = new ItemStore();
  private disposed = false;
  private epoch = 0;
  /** Whether the item's events apply now (false while a load or reload is in flight: they are held). */
  private loaded = false;
  /** Whether any load succeeded: later loads are reloads. */
  private everLoaded = false;
  private replacedStore = false;
  /** Bumped each time a reload adopts a new timeline; writes from an older one are not applied. */
  private timelineCount = 0;
  /** The latest `get_board` request for status names; only its answer applies. */
  private statusRequest = 0;
  /**
   * A reload's read is in flight. Its own state: no page request, re-pull
   * or write starts from it (each would start from a timeline that may be
   * about to be replaced). A description save waits for it to settle.
   */
  private reloadPending = false;
  private settleReload: () => void = () => undefined;
  private reloadSettled: Promise<void> = Promise.resolve();
  private pending: EventEnvelope[] = [];
  /**
   * More events arrived during a read than `pending` holds: the held ones
   * are incomplete and are never replayed. Once the read settles the item is
   * read again as a reload (a new timeline, lists paged again), the same
   * recovery as a stream reset.
   */
  private pendingOverflowed = false;
  /**
   * An overflow lost events, and no read that started after it has
   * succeeded yet. Only such a read clears it (a read failing, or itself
   * overflowing, keeps it, and a failure schedules the backoff retry).
   */
  private recoveryOwed = false;
  private recoveryTimer: unknown = null;
  private recoveryFailures = 0;
  private readonly setTimer: (fn: () => void, ms: number) => unknown;
  private readonly clearTimer: (handle: unknown) => void;
  private readonly abort = new AbortController();
  private statusNames = new Map<string, { name: string; category: StatusCategory; role?: string }>();
  private statusRows: readonly Status[] = [];
  private related = new Map<string, { item?: Related | null; version: number; seq: number; request?: { epoch: number }; failedAt?: number }>();
  /** The epoch of the comment or history page request in flight (-1: none). */
  private commentsEpoch = -1;
  private historyEpoch = -1;
  private attachmentsEpoch = -1;
  private commentsError: unknown = null;
  private historyError: unknown = null;
  private readonly transport: AttachmentTransport | undefined;
  private readonly commentPage: number | undefined;
  private readonly historyPage: number | undefined;
  private uploading = 0;
  private uploads?: AbortController;
  private failedLoad: unknown = null;
  private revalidation = false;
  private readonly requiresGrant: boolean;
  private readonly writesBlocked: (() => boolean) | undefined;
  private readonly readOnly: (() => boolean) | undefined;
  /** The dependency-row re-read: none, one in flight, or one in flight with another owed after it. */
  private depsRefresh: "idle" | "running" | "again" = "idle";
  /**
   * Events that may concern a dependency the held rows do not list yet (one
   * just added, read by a `get_item` still in flight). Each remembered event
   * takes the next tick; a read notes the tick it started at, so when it
   * lands, an event after its start about a dependency it lists means its
   * row may predate that event: one more read follows.
   */
  private depTick = 0;
  /** Re-reads (`repull`) in flight. Load reads hold their events and replay them on the adopted rows. */
  private detailReads = 0;
  private latestRead = 0;
  settledWaits?: ItemCard["waits"];
  /** Unlisted items with an event while a read was in flight: id → tick of the latest. */
  private depEvents = new Map<string, number>();
  /** The tick at which `depEvents` was full and an event was not remembered (-1: never). */
  private depEventsOverflow = -1;
  /** Dependencies the item's own `item_updated` added, until a read started after that lands: id → tick. */
  private expectedDeps = new Map<string, number>();
  /** The thread reader (`threadReader.ts`, a lazy chunk), once a long task needs it. */
  private reader: Promise<ThreadReader> | undefined;

  /**
   * @param ref how to name the item until it loads: `<board>#<number>`.
   * @param board the board (its `brd_…` id), for status names.
   */
  constructor(
    private readonly rpc: Rpc,
    private readonly ref: string,
    readonly board: string,
    options: ItemControllerOptions = {},
  ) {
    this.setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.clearTimer = options.clearTimer ?? ((handle) => clearTimeout(handle as ReturnType<typeof setTimeout>));
    this.transport = options.attachments;
    this.requiresGrant = options.requiresGrant ?? false;
    this.writesBlocked = options.writesBlocked;
    this.readOnly = options.readOnly;
    this.commentPage = options.commentPage;
    this.historyPage = options.historyPage;
    let parent: string | undefined;
    this.store.subscribe(() => {
      const next = this.store.card?.parent_id;
      if (parent !== undefined && parent !== next) this.related.delete(parent);
      parent = next;
    });
  }

  private commentLimit(): number {
    return this.commentPage ?? (this.store.card?.kind === "project" ? PROJECT_COMMENT_PAGE : COMMENT_PAGE);
  }

  private historyLimit(): number {
    return this.historyPage ?? (this.store.card?.kind === "project" ? PROJECT_HISTORY_PAGE : HISTORY_PAGE);
  }

  /** Whether the daemon offers attachments (the panel shows their section and controls). */
  get attachmentsEnabled(): boolean { return this.transport !== undefined; }
  /** Files of this controller still uploading; draft watchers hear when it is back to 0. */
  get uploadCount(): number { return this.uploading; }
  cancelUploads(): void {
    const uploads = this.uploads;
    this.uploads = undefined;
    uploads?.abort("discard");
  }
  get attachmentsLoading(): boolean { return this.attachmentsEpoch === this.epoch; }

  get isDisposed(): boolean { return this.disposed; }
  /**
   * The error that stopped the first load or made a hosted item unavailable,
   * until a load succeeds. Subscribers of the store are notified when it is
   * set and when it clears.
   */
  get loadError(): unknown { return this.failedLoad; }
  get revalidating(): boolean { return this.revalidation; }
  get commentsLoading(): boolean { return this.commentsEpoch === this.epoch; }
  get historyLoading(): boolean { return this.historyEpoch === this.epoch; }
  /** The last comment page request's failure, until a retry succeeds. */
  get commentsFailed(): unknown { return this.commentsError; }
  get historyFailed(): unknown { return this.historyError; }
  /**
   * The daemon's store changed under a reload (a restore): nothing held is
   * comparable, this controller is disposed, and the view starts a new one.
   */
  get replaced(): boolean { return this.replacedStore; }
  /** How many reloads adopted a new timeline (0 before any). */
  get timeline(): number { return this.timelineCount; }
  /** Whether a reload's read is in flight (pages, re-pulls and writes wait or are refused). */
  get reloading(): boolean { return this.reloadPending; }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.epoch += 1;
    this.pending = [];
    this.pendingOverflowed = false;
    this.recoveryOwed = false;
    if (this.recoveryTimer !== null) this.clearTimer(this.recoveryTimer);
    this.recoveryTimer = null;
    this.abort.abort();
    this.uploads?.abort();
    // A save waiting for the reload stops waiting (it then finds the item closed).
    this.reloadPending = false;
    this.settleReload();
  }

  /** Invalidates reads and blocks writes until a fresh item load succeeds. */
  suspendForRevalidation(): void {
    this.epoch += 1;
    this.loaded = false;
    this.revalidation = true;
    this.related.clear();
    this.pending = [];
    this.pendingOverflowed = false;
    this.recoveryOwed = false;
    if (this.recoveryTimer !== null) this.clearTimer(this.recoveryTimer);
    this.recoveryTimer = null;
    if (this.reloadPending) this.endReloadPending();
    else this.store.touch();
  }

  statusName(id: string): string | undefined {
    return this.statusNames.get(id)?.name;
  }

  /** A status's current name and category (history entries without snapshots). */
  status(id: string): { name: string; category: StatusCategory } | undefined {
    return this.statusNames.get(id);
  }

  /** A status's category and role (a move's category mapping); undefined until `get_board` answers. */
  statusInfo(id: string): { category: StatusCategory; role?: string } | undefined {
    return this.statusNames.get(id);
  }

  /**
   * Loads the item, then its first comment and history pages, and the
   * board's status names. Events received meanwhile are held and replayed.
   * A later call is a reload (after the board view reset: events in the gap
   * were never delivered). Only once its read succeeds does it adopt a new
   * timeline: the item as read, whatever its versions, and both lists
   * emptied and paged again from the start. A reload that finds the item
   * gone marks it deleted; one that finds another store marks this
   * controller `replaced`. A reload that fails otherwise keeps the old
   * timeline (its lists keep paging, or offer Retry) and rejects; so does
   * a first load (its error is `loadError`). Returns true when this load
   * installs a fresh timeline.
   */
  async load(): Promise<true | void> {
    if (this.disposed) return;
    const epoch = ++this.epoch;
    const first = !this.everLoaded;
    const waits = this.store.card?.waits;
    const read = this.latestRead;
    // Events wait for the read, then apply on top of it. Events held before
    // this read was sent are covered by it, so the buffer starts empty; the
    // recovery obligation of an earlier overflow stays until this read
    // succeeds (a scheduled retry is superseded by this read meanwhile).
    this.loaded = false;
    this.pending = [];
    this.pendingOverflowed = false;
    if (this.recoveryTimer !== null) this.clearTimer(this.recoveryTimer);
    this.recoveryTimer = null;
    if (!first) this.beginReloadPending();
    let recover = false;
    try {
      const result = await this.call("get_item", { item: this.store.id ?? this.ref });
      if (epoch !== this.epoch) return;
      if (this.store.storeId !== null && cursorStoreId(result.cursor) !== this.store.storeId) {
        // A restored store: nothing held is comparable any more.
        this.replacedStore = true;
        this.dispose();
        this.store.touch();
        return;
      }
      recover = this.pendingOverflowed;
      if (first) {
        this.store.applyDetail(result.item, result.cursor);
      } else {
        this.timelineCount += 1;
        // A new request epoch with the new timeline: a page or re-pull started
        // under the old one neither applies nor blocks the fresh first pages.
        this.epoch += 1;
        this.store.adoptReload(result.item, result.cursor);
        this.related.clear();
        // A new timeline: the held events replay onto the rows it lists.
        this.expectedDeps.clear();
        // An overflow keeps the reload pending: the recovery read follows at once.
        if (!recover) this.endReloadPending();
      }
      this.everLoaded = true;
      const hadError = this.failedLoad !== null;
      this.failedLoad = null;
      if (!recover) {
        // This read started after any earlier overflow and lost nothing itself.
        this.recoveryOwed = false;
        this.recoveryFailures = 0;
        if (this.revalidation || hadError) {
          this.revalidation = false;
          this.store.touch();
        }
        this.replayPending();
      } else if (hadError) this.store.touch();
    } catch (error) {
      if (epoch !== this.epoch) return;
      if (read === this.latestRead) this.settledWaits = waits;
      if (!first) this.endReloadPending();
      if (this.requiresGrant && errorCode(error) === "not_found") {
        this.markUnavailable(error);
        throw error;
      }
      // Keep grant guidance if a retry fails for a different reason.
      if (this.requiresGrant && errorCode(this.failedLoad) === "not_found") throw error;
      if (first || this.revalidation) {
        this.failedLoad = error;
        this.store.touch();
        if (this.recoveryOwed) this.scheduleRecovery();
        throw error;
      }
      if (errorCode(error) === "not_found") {
        // Deleted during the gap: its `item_deleted` was never delivered.
        this.store.markDeleted();
        this.dispose();
        return;
      }
      // Still the old timeline: keep applying events, and keep both lists
      // paging (a page this reload's epoch dropped is requested again). While
      // an overflow's lost events are unread, read again with backoff.
      if (this.recoveryOwed) this.scheduleRecovery();
      this.replayPending();
      this.ensurePages();
      throw error;
    }
    if (recover) {
      // Events were lost while the read was in flight: never replay a
      // truncated buffer; read again as a reload (a reset's recovery).
      return this.load();
    }
    void this.loadStatuses();
    this.ensurePages();
    return true;
  }

  private markUnavailable(error: unknown): void {
    this.epoch += 1;
    this.loaded = false;
    this.recoveryOwed = false;
    this.failedLoad = error;
    this.store.touch();
  }

  /** Reads the item again after an overflow whose read failed: 1 s doubling to 30 s, until one succeeds. */
  private scheduleRecovery(): void {
    if (this.disposed || this.recoveryTimer !== null) return;
    const delay = Math.min(RECOVERY_MAX_MS, RECOVERY_BASE_MS * 2 ** this.recoveryFailures);
    this.recoveryFailures += 1;
    this.recoveryTimer = this.setTimer(() => {
      this.recoveryTimer = null;
      if (this.disposed) return;
      this.load().catch(() => {
        // A failure schedules the next attempt while the lost events are unread.
        if (!this.disposed && this.recoveryOwed && this.recoveryTimer === null) this.scheduleRecovery();
      });
    }, delay);
  }

  private beginReloadPending(): void {
    if (!this.reloadPending) {
      this.reloadPending = true;
      this.reloadSettled = new Promise((resolve) => (this.settleReload = resolve));
    }
    this.store.touch();
  }

  private endReloadPending(): void {
    if (!this.reloadPending) return;
    this.reloadPending = false;
    this.settleReload();
    this.store.touch();
  }

  /** Requests a list's first page when none is loaded (a failure then offers Retry). */
  private ensurePages(): void {
    if (!this.store.comments.loaded) void this.loadMoreComments();
    if (!this.store.history.loaded) void this.loadMoreHistory();
    if (this.transport !== undefined && !this.store.attachments.loaded) void this.loadMoreAttachments();
  }

  private replayPending(): void {
    this.loaded = true;
    const held = this.pending;
    this.pending = [];
    // An overflowed buffer is incomplete: none of it is replayed (the caller recovers).
    if (this.pendingOverflowed) {
      this.pendingOverflowed = false;
      return;
    }
    for (const event of held) this.applyEvent(event);
  }

  applyEvent(event: EventEnvelope): void {
    if (this.disposed) return;
    // A changed status set (of either kind) renames, adds or removes names.
    if (STATUS_EVENTS.has(event.kind)) void this.loadStatuses();
    if (!this.loaded) {
      if (this.pendingOverflowed) return;
      if (this.pending.length < MAX_PENDING) {
        this.pending.push(event);
      } else {
        // Never a silent drop: reads continue until one that started after this succeeds.
        this.pendingOverflowed = true;
        this.recoveryOwed = true;
        this.pending = [];
      }
      return;
    }
    const effect = this.store.applyEvent(event);
    if (effect.deleted) {
      this.dispose();
      return;
    }
    const relatedData = isRecord(event.data) ? event.data : undefined;
    const relatedId = this.sameStore(event.cursor) ? (event.item ?? (typeof relatedData?.item_id === "string" ? relatedData.item_id : undefined)) : undefined;
    if (relatedId && this.related.has(relatedId)) {
      if (event.kind === "item_deleted") this.putRelated(relatedId, null, Infinity, event.seq);
      else if (isRecord(relatedData?.item) && relatedData.item.id === relatedId && typeof relatedData.item.version === "number" && typeof relatedData.item.status_id === "string") {
        this.putRelated(relatedId, relatedData.item as unknown as ItemCard, relatedData.item.version, event.seq);
      }
    }
    // Before any read this event starts, so that read counts as after it.
    this.noteDependencyEvent(event);
    if (effect.repull) void this.repull();
    else if (effect.waits || this.store.concernsDependency(event) || this.concernsRelated(event)) this.refreshDependencies();
  }

  /**
   * Whether `event` is about a task the relation rows list (renamed, moved,
   * deleted): their titles and status categories are read live, so the item
   * is read again (coalesced with the dependency re-reads).
   */
  private concernsRelated(event: EventEnvelope): boolean {
    const id = this.store.dependencyEventItem(event);
    return id !== undefined && this.store.listsRelation(id);
  }

  /**
   * Remembers what a read in flight may not reflect: the item's own
   * `item_updated` adding dependencies (tracked until a read started after
   * it lands), and events about unlisted items while a read is in flight.
   * An event about an expected dependency with no read in flight re-reads.
   */
  private noteDependencyEvent(event: EventEnvelope): void {
    if (event.kind === "item_updated" && event.item === this.store.id) {
      for (const id of addedDependencies(event.data)) {
        if (this.expectedDeps.size >= MAX_DEPENDENCY_WATCH && !this.expectedDeps.has(id)) break;
        this.expectedDeps.set(id, ++this.depTick);
      }
      return;
    }
    const id = this.store.dependencyEventItem(event);
    // A listed dependency's event re-reads directly (`refreshDependencies`).
    if (id === undefined || this.store.listsDependency(id)) return;
    if (this.detailReads > 0) {
      if (this.depEvents.has(id) || this.depEvents.size < MAX_DEPENDENCY_WATCH) this.depEvents.set(id, ++this.depTick);
      else this.depEventsOverflow = ++this.depTick;
    } else if (this.expectedDeps.has(id)) {
      this.refreshDependencies();
    }
  }

  /**
   * A re-read settled (`adopted`: its answer applied). It owes one more
   * read when an event since it started concerns a dependency the rows now
   * list (or events overflowed meanwhile and the rows list any); the
   * dependencies it was expected to list are no longer pending. With no read
   * left in flight, nothing remembered is needed any more.
   */
  private settleDetailRead(start: number, adopted: boolean): void {
    this.detailReads -= 1;
    let follow = false;
    if (adopted) {
      // The rows watched: the dependencies and this board's dependents (`listsDependency`).
      const listed = [...this.store.dependencies, ...this.store.dependents].filter((dep) => this.store.listsDependency(dep.id));
      follow = listed.some((dep) => (this.depEvents.get(dep.id) ?? -1) > start) || (this.depEventsOverflow > start && listed.length > 0);
      for (const [id, tick] of this.expectedDeps) if (tick <= start) this.expectedDeps.delete(id);
    }
    if (this.detailReads === 0) {
      this.depEvents.clear();
      this.depEventsOverflow = -1;
    }
    if (follow) this.refreshDependencies();
  }

  /**
   * Re-reads the item when a dependency or dependent row is another board's
   * task (the panel calls it every 30 s while the page is visible, and when
   * the window regains focus or visibility): that task's changes, its done
   * state included, never reach this board's stream. Nothing when every row
   * is on this board, after dispose or while a reload is pending (its read
   * brings the rows); coalesced with the dependency re-reads, one in flight.
   */
  refreshCrossBoard(): void {
    if (this.disposed || this.reloadPending || !this.store.hasCrossBoardRows) return;
    this.refreshDependencies();
  }

  /**
   * Re-reads the item for its dependency rows after an event about one of
   * its dependencies. One read at a time: events arriving while it is in
   * flight coalesce into a single read after it (a burst costs two reads).
   */
  private refreshDependencies(): void {
    if (this.disposed) return;
    if (this.depsRefresh !== "idle") {
      this.depsRefresh = "again";
      return;
    }
    this.depsRefresh = "running";
    void this.repull().finally(() => {
      const again = this.depsRefresh === "again";
      this.depsRefresh = "idle";
      if (again) this.refreshDependencies();
    });
  }

  /**
   * Requests the next (older) comment page (the newest page when none is
   * loaded). Never rejects: a failure is kept in `commentsFailed` for a
   * retry. A request from before a reload neither blocks nor applies.
   */
  async loadMoreComments(): Promise<void> {
    const list = this.store.comments;
    const id = this.store.id;
    if (this.disposed || this.reloadPending || this.commentsEpoch === this.epoch || list.complete || id === null) return;
    const epoch = this.epoch;
    this.commentsEpoch = epoch;
    this.commentsError = null;
    this.store.touch();
    try {
      const after = list.next;
      const page = await this.call("list_comments", { item: id, limit: this.commentLimit(), newest_first: true, ...(after === undefined ? {} : { after }) });
      if (epoch === this.epoch && this.sameStore(page.cursor)) this.store.applyCommentsPage(page);
    } catch (error) {
      if (epoch === this.epoch && !this.disposed) this.commentsError = error;
    } finally {
      if (this.commentsEpoch === epoch) this.commentsEpoch = -1;
      this.store.touch();
    }
    // Live comments overflowed before the first page landed: read the first page again.
    if (epoch === this.epoch && list.reread && this.commentsError === null) void this.loadMoreComments();
  }

  /** Requests the next (older) history page; like `loadMoreComments`, never rejects. */
  async loadMoreHistory(): Promise<void> {
    const list = this.store.history;
    const id = this.store.id;
    if (this.disposed || this.reloadPending || this.historyEpoch === this.epoch || list.complete || id === null) return;
    const epoch = this.epoch;
    this.historyEpoch = epoch;
    this.historyError = null;
    const after = list.next;
    this.store.touch();
    try {
      const page = await this.call("item_history", { item: id, limit: this.historyLimit(), newest_first: true, ...(after === undefined ? {} : { after }) });
      if (epoch === this.epoch && this.sameStore(page.cursor)) this.store.applyHistoryPage(page);
    } catch (error) {
      if (epoch === this.epoch && !this.disposed) {
        if (after !== undefined && errorCode(error) === "snapshot_required") list.reset();
        this.historyError = error;
      }
    } finally {
      if (this.historyEpoch === epoch) this.historyEpoch = -1;
      this.store.touch();
    }
    // Live events overflowed before the first page landed: read the first page again.
    if (epoch === this.epoch && list.reread && this.historyError === null) void this.loadMoreHistory();
  }

  /**
   * Requests the next older page of history, and of comments too when the
   * comment list still has older pages (`next`). Each list keeps its own
   * in-flight guard and error state.
   */
  async loadOlder(): Promise<void> {
    const tasks: Promise<void>[] = [this.loadMoreHistory()];
    if (this.store.comments.next !== undefined) tasks.push(this.loadMoreComments());
    await Promise.all(tasks);
  }

  /** Requests the next attachment page (the item's and its comments'); like `loadMoreComments`, never rejects. */
  async loadMoreAttachments(limit = Infinity): Promise<void> {
    const set = this.store.attachments;
    const id = this.store.id;
    if (this.transport === undefined || this.disposed || this.reloadPending || this.attachmentsEpoch === this.epoch || set.complete || id === null) return;
    const epoch = this.epoch;
    this.attachmentsEpoch = epoch;
    const cap = set.retryCap ?? set.size + limit;
    set.retryCap = undefined;
    this.store.touch();
    try {
      const after = set.next;
      if (cap <= set.size) return;
      const page = await this.call("list_attachments", { item: id, limit: Math.min(ATTACHMENT_PAGE, cap - set.size), after });
      if (epoch !== this.epoch || !this.sameStore(page.cursor)) return;
      const remaining = Math.max(0, cap - set.size);
      if (page.items.length > remaining) {
        page.items.length = remaining;
        page.next = after;
      }
      this.store.applyAttachmentsPage(page);
    } catch {
      if (epoch === this.epoch && !this.disposed) set.retryCap = cap;
    } finally {
      if (this.attachmentsEpoch === epoch) this.attachmentsEpoch = -1;
      this.store.touch();
    }
  }

  /**
   * Reads one attachment by id (a link to one beyond the loaded pages, or a
   * replayed upload) and
   * adds it when it belongs to this item and was not removed. Never
   * rejects. A missing file or malformed id on the same timeline returns "missing".
   */
  async fetchAttachment(attachment: string): Promise<boolean | "missing"> {
    const set = this.store.attachments;
    if (set.has(attachment)) return true;
    if (this.transport === undefined || this.disposed || this.store.id === null || set.wasRemoved(attachment)) return false;
    // Applied only on the timeline it was asked on: an answer that lands
    // after a reload could restore an attachment removed meanwhile.
    const epoch = this.epoch;
    try {
      const got = await this.call("get_attachment", { attachment });
      if (this.disposed || epoch !== this.epoch || !this.sameStore(got.cursor)) return false;
      if (got.attachment.item_id !== this.store.id || set.wasRemoved(attachment)) return false;
      set.add([got.attachment]);
      this.store.touch();
      return true;
    } catch (error) {
      if (epoch !== this.epoch) return false;
      const code = errorCode(error);
      return code === "not_found" || code === "invalid_request" ? "missing" : false;
    }
  }

  /**
   * Uploads files one after another to the item, or to one of its comments.
   * The outcome names what attached and what failed, including files left
   * unsent when access changes. Each answer applies on its upload's timeline.
   * Its event dedups by id. A file with its own `key`
   * sends it, so a send again of the same file replays the first upload; a
   * replayed answer is read again by id (`fetchAttachment`), since the
   * attachment may be removed since then.
   */
  async uploadAttachments(files: readonly UploadFile[], comment?: string, board = this.board): Promise<UploadOutcome> {
    const transport = this.transport;
    if (transport === undefined) throw new Error("this daemon does not take attachments");
    const id = this.requireId();
    const outcome: UploadOutcome = { attached: [], failed: [] };
    const signal = (this.uploads ??= new AbortController()).signal;
    this.uploading += files.length;
    notifyDraftsChanged();
    let stop: unknown;
    for (const file of files) {
      const timeline = this.timelineCount;
      try {
        if (signal.reason === "discard") {
          outcome.discarded ??= "";
          continue;
        }
        if (stop) throw stop;
        this.requireId(true);
        const result = await transport.upload(
          { item: id, name: file.name, if_board: board, comment, idempotency_key: file.key },
          file.blob,
          signal,
          () => { this.requireId(true); },
        );
        if (result.replayed) void this.fetchAttachment(result.attachment.id);
        else if (this.current(timeline) && this.sameStore(result.cursor)) this.store.applyOwnAttachment(result.attachment);
        outcome.attached.push(result.attachment);
      } catch (error) {
        if (signal.reason === "discard") {
          outcome.discarded ??= file.name;
          continue;
        }
        if (errorReason(error) === "board_mismatch" || (this.disposed && (this.store.card?.board_id ?? this.board) !== this.board && (error = new Error("the item moved")))) stop = error;
        outcome.failed.push({ name: file.name, error });
      } finally {
        this.uploading -= 1;
        if (this.uploading === 0) notifyDraftsChanged();
      }
    }
    return outcome;
  }

  /** Removes an attachment (the daemon allows the uploader, the item's owner and a board admin). */
  async deleteAttachment(attachment: string): Promise<void> {
    this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("delete_attachment", { attachment });
    if (this.current(timeline)) this.store.applyRemovedAttachment(result.attachment.id);
  }

  /** An attachment's bytes (bearer header; the caller makes and revokes the object URL). */
  downloadAttachment(attachment: string, signal?: AbortSignal, read?: AttachmentReader): Promise<Blob> {
    if (this.transport === undefined || this.disposed) return Promise.reject(new Error("the item panel is closed"));
    // Closing the panel aborts it too.
    const both = signal === undefined ? this.abort.signal : typeof AbortSignal.any === "function" ? AbortSignal.any([signal, this.abort.signal]) : signal;
    return this.transport.download(attachment, both, read);
  }

  /**
   * What a description edit may start from: the held text with the version
   * that text is as of, or null while the text is stale (an `item_updated`
   * named the description and the re-pull has not landed). Never the card's
   * version: it can be newer than the text, and `if_version` would then
   * accept an edit of old text over a newer description.
   */
  editBase(): EditBase | null {
    const store = this.store;
    if (store.textStale || store.descriptionVersion < 0) return null;
    return { text: store.description, version: store.descriptionVersion, timeline: this.timelineCount };
  }

  /** The base after a conflict: `editBase`, or the held text as is when it is (still) stale. */
  rebaseEdit(): EditBase {
    return this.editBase() ?? { text: this.store.description, version: this.store.descriptionVersion, timeline: this.timelineCount };
  }

  /** `editBase`, re-pulling the item first when the held text is stale; null if it stays stale. */
  async beginEdit(): Promise<EditBase | null> {
    if (this.store.textStale) await this.repull();
    return this.editBase();
  }

  /**
   * Saves a description edited from `base` (the text and version the editor
   * started from) with `if_version`. On a version conflict the newer item
   * is fetched; when its text is still `base.text` (another field changed)
   * the save is retried once on the new version, else the caller shows the
   * newer text and keeps the draft. A base from before a reload is never
   * sent (the reloaded timeline may reuse its version for other text): the
   * caller shows the current text for review, and saves again from it.
   */
  async saveDescription(draft: string, base: EditBase): Promise<SaveResult> {
    let version = base.version;
    for (let attempt = 0; attempt < 2; attempt += 1) {
      // Never sent from a pending reload: wait for it to settle; if it adopted
      // a new timeline, the user reviews the current text first.
      if (this.reloadPending) await this.reloadSettled;
      if (this.writeUnavailable) return { ok: false, conflict: false, error: this.failedLoad ?? new Error("the item is closed") };
      if (base.timeline !== this.timelineCount) {
        if (this.store.textStale) await this.repull();
        return { ok: false, conflict: true, reason: "reloaded" };
      }
      const id = this.store.id;
      if (id === null) return { ok: false, conflict: false, error: new Error("the item is closed") };
      const timeline = this.timelineCount;
      try {
        const result = await this.call("update_item", { item: id, description: draft, if_version: version });
        // Saved. After a reload meanwhile, the stream and the snapshot say what the item is.
        if (timeline === this.timelineCount) {
          this.store.applyWritten(result.item, { description: draft, links: this.store.links, base: version }, this.writtenSeq(result.cursor));
          // The answer has no occurrences: the new text's mentions come with a re-read.
          if (draft.includes("@")) this.store.wantMentions(result.item.version);
          if (this.store.textStale || this.store.mentionsStale) void this.repull();
        }
        return saved(result);
      } catch (error) {
        if (!(errorCode(error) === "conflict" && errorReason(error) === "version_mismatch")) return { ok: false, conflict: false, error };
        await this.repull();
        if (this.writeUnavailable) return { ok: false, conflict: false, error: this.failedLoad ?? error };
        if (timeline !== this.timelineCount) return { ok: false, conflict: true, reason: "reloaded" };
        if (this.store.description !== base.text || attempt > 0) return { ok: false, conflict: true, reason: "changed" };
        version = this.store.descriptionVersion;
      }
    }
    return { ok: false, conflict: true, reason: "changed" };
  }

  /** What the title editor starts from (null before the item loads). */
  titleBase(): TitleBase | null {
    const card = this.store.card;
    return card === null ? null : { title: card.title, version: card.version, timeline: this.timelineCount };
  }

  /**
   * Renames the item from `base` (the title and version the editor started
   * from) with `if_version`, the description editor's rules: a version
   * conflict re-reads the item and retries once when the title is still
   * `base.title` (another field changed), else the caller shows the newer
   * title and keeps the draft; a base from before a reload is never sent.
   * Mentions in it are parsed by the daemon; its answer's outcome is passed on.
   */
  async saveTitle(draft: string, base: TitleBase): Promise<SaveResult> {
    let version = base.version;
    for (let attempt = 0; attempt < 2; attempt += 1) {
      if (this.reloadPending) await this.reloadSettled;
      if (this.writeUnavailable) return { ok: false, conflict: false, error: this.failedLoad ?? new Error("the item is closed") };
      if (base.timeline !== this.timelineCount) return { ok: false, conflict: true, reason: "reloaded" };
      const id = this.store.id;
      if (id === null) return { ok: false, conflict: false, error: new Error("the item is closed") };
      const timeline = this.timelineCount;
      try {
        const result = await this.call("update_item", { item: id, title: draft, if_version: version });
        if (timeline === this.timelineCount) {
          this.store.applyWritten(result.item, undefined, this.writtenSeq(result.cursor));
          if (draft.includes("@")) {
            this.store.wantMentions(result.item.version);
            void this.repull();
          }
        }
        return saved(result);
      } catch (error) {
        if (!(errorCode(error) === "conflict" && errorReason(error) === "version_mismatch")) return { ok: false, conflict: false, error };
        await this.repull();
        if (this.writeUnavailable) return { ok: false, conflict: false, error: this.failedLoad ?? error };
        if (timeline !== this.timelineCount) return { ok: false, conflict: true, reason: "reloaded" };
        const card = this.store.card;
        if (card === null || card.title !== base.title || attempt > 0) return { ok: false, conflict: true, reason: "changed" };
        version = card.version;
      }
    }
    return { ok: false, conflict: true, reason: "changed" };
  }

  /**
   * Sets the priority (`update_item { priority }`) under the caller's
   * idempotency key, guarded by `ifVersion`. The caller sends the item's version,
   * so a change by another client meanwhile is a conflict, not a lost update.
   */
  async setPriority(priority: Priority, key: string, ifVersion: number): Promise<ItemCard> {
    return this.updateProperties({ priority, if_version: ifVersion }, key);
  }

  /** Applies a property write's answer even before its event arrives. */
  async updateProperties(params: Omit<ParamsOf<"update_item">, "item">, key: string, boardItem?: string): Promise<ItemCard> {
    const timeline = this.timelineCount;
    const send = boardItem === undefined ? this.call : this.rpc;
    const result = await send("update_item", { ...params, item: boardItem ?? this.requireId() }, undefined, { idempotency_key: key });
    this.written(result.item, timeline, result.cursor);
    return result.item;
  }

  /**
   * Sets or clears the estimate (`update_item { estimate }`) under
   * the caller's idempotency key, guarded by the card's version: a change
   * from another client meanwhile (a move to another board, whose scale
   * differs, included) is `conflict`, not a value on the wrong item state.
   * The daemon refuses a value off the board's scale (`invalid_request`).
   */
  async setEstimate(estimate: number | null, key: string, ifVersion: number): Promise<ItemCard> {
    return this.updateProperties({ estimate, if_version: ifVersion }, key);
  }

  /**
   * Sets or clears the due date (`update_item { due }`) under the
   * caller's idempotency key, guarded by the card's version: a change from
   * another client meanwhile is `conflict`, not a date on the wrong item state.
   */
  async setDue(due: string | null, key: string, ifVersion: number): Promise<ItemCard> {
    return this.updateProperties({ due, if_version: ifVersion }, key);
  }

  async setMilestone(milestone: string | null, project: string, key: string, ifVersion: number): Promise<ItemCard> {
    const timeline = this.timelineCount;
    const result = await this.call(
      "set_task_milestone",
      { task: this.requireId(), project, ...(milestone === null ? {} : { milestone }), if_version: ifVersion },
      undefined,
      { idempotency_key: key },
    );
    this.written(result.item, timeline, result.cursor);
    return result.item;
  }

  /** The board's statuses (both kinds, in board order), for the status picker; empty until read. */
  statuses(): readonly Status[] {
    return this.statusRows;
  }

  /**
   * Moves the item to `status` (the column's top, as a pick from a card does)
   * under the caller's key, if it is still at `ifVersion`: a move made
   * meanwhile in another session is refused (`version_mismatch`), never
   * overwritten.
   */
  async setStatus(status: string, key: string, ifVersion: number): Promise<ItemCard> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("move_item", { item: id, to: { status, position: "top" }, if_version: ifVersion }, undefined, { idempotency_key: key });
    this.written(result.item, timeline, result.cursor);
    return result.item;
  }

  async addLink(link: Link): Promise<void> {
    await this.writeDetail({ add_links: [link] });
  }

  async removeLink(link: Link): Promise<void> {
    await this.writeDetail({ remove_links: [link] });
  }

  /**
   * Makes the task depend on another task, of its board or (with
   * `task.cross_board_dependencies`) another one (`ref`: a task id or
   * `<board-slug>#<number>`). The daemon refuses a cycle with
   * `conflict/dependency_cycle` (rejected for the panel to word); adding one
   * already there changes nothing. The list comes from a re-pull.
   */
  async addDependency(ref: string): Promise<void> {
    await this.writeDetail({ add_dependencies: [ref] });
  }

  /** Removes a dependency (by its task id); one already gone changes nothing. */
  async removeDependency(id: string): Promise<void> {
    await this.writeDetail({ remove_dependencies: [id] });
  }

  /**
   * Adds a pull-request reference, sent as typed (`owner/repo#123` or a
   * GitHub PR URL): the daemon canonicalizes and validates it, and a
   * malformed one rejects with its `invalid_request` for the panel to show.
   */
  async addPullRequest(raw: string): Promise<void> {
    await this.writePullRequests({ add_pull_requests: [raw] });
  }

  /** Removes a pull-request reference (a canonical one, as the card carries it). */
  async removePullRequest(ref: string): Promise<void> {
    await this.writePullRequests({ remove_pull_requests: [ref] }, ref);
  }

  /**
   * Sets a field (`update_item { set_fields }`): `expected` is the value the
   * edit started from (undefined for a new key). Fields are card fields, so
   * the write carries the card's `if_version`; a version conflict re-pulls
   * and retries once. Before each attempt the held value must still be
   * `expected`, so another writer's value is never overwritten unseen
   * (`FieldChangedError`); a field already holding the value is done.
   */
  async setField(key: string, value: string, expected: string | undefined): Promise<void> {
    const wanted = value.trim();
    await this.writeField({ set_fields: { [key]: wanted } }, key, expected, wanted);
  }

  /** Removes a field (`update_item { unset_fields }`), with `setField`'s rules; one already gone is done. */
  async unsetField(key: string, expected: string): Promise<void> {
    await this.writeField({ unset_fields: [key] }, key, expected, undefined);
  }

  /**
   * Replies to the thread of `root` (manifest feature `comment.threads`).
   * The reply shows in its thread at once as pending; the answer replaces it
   * by id (its event, before or after, adds no second one), and a refusal
   * (or a reload first) removes it before the error reaches the caller. When
   * its own event came first, the reply is posted: a lost answer then
   * resolves with that reply, so its draft never comes back as a new one.
   * Resolves with the written reply.
   */
  async addReply(root: string, body: string, author: { id: string; name: string }, key: string): Promise<Comment> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const pending = this.store.addPendingReply(root, body, author, Date.now());
    let result: CommentWritten;
    try {
      result = await this.call("add_comment", { item: id, body, kind: "comment", reply_to: root }, undefined, { idempotency_key: key });
    } catch (error) {
      const posted = this.store.threads.posted(pending.key);
      this.store.dropPendingReply(pending.key);
      if (posted !== undefined) return posted;
      throw error;
    }
    if (this.current(timeline)) this.store.applyOwnComment(result.comment, result.comment_count, result.cursor, pending.key);
    else this.store.dropPendingReply(pending.key);
    return result.comment;
  }

  /**
   * Resolves the thread of `root`, with `answer` (one of its replies) as the
   * answer. Not optimistic: the thread shows resolved from its
   * `thread_resolved` event, by seq; a thread already resolved stays as the
   * daemon holds it (a no-op without an event), and the stream shows that.
   */
  async resolveThread(root: string, answer: string | undefined, key: string): Promise<void> {
    this.requireId();
    await this.call("resolve_thread", answer === undefined ? { root } : { root, answer }, undefined, { idempotency_key: key });
  }

  /** Reopens the thread of `root`; shown from its `thread_reopened` event, like a resolve. */
  async reopenThread(root: string, key: string): Promise<void> {
    this.requireId();
    await this.call("reopen_thread", { root }, undefined, { idempotency_key: key });
  }

  /**
   * Reads every reply of `root` when the panel does not hold them all (the
   * history and the comment list both still paging), with the thread reader
   * (`threadReader.ts`, a lazy chunk loaded then; its rules are there).
   * Never rejects: a chunk that fails to load is loaded again on the next
   * call.
   */
  wantThread(root: string): void {
    const idle = () => this.reloadPending || this.unavailable;
    if (idle() || this.store.threadComplete(root)) return;
    this.reader ??= import("./threadReader").then(
      (m) =>
        new m.ThreadReader({
          store: this.store,
          epoch: () => this.epoch,
          idle,
          list: async (params) => {
            const page = await ("root" in params ? this.call("list_thread", params) : this.call("list_comments", { ...params, item: this.readId(), newest_first: true }));
            return this.sameStore(page.cursor) ? page : undefined;
          },
          setTimer: this.setTimer,
        }),
    );
    this.reader.then(
      (reader) => reader.want(root),
      () => (this.reader = undefined),
    );
  }

  /**
   * Adds a comment (mentions in it are parsed by the daemon); resolves with
   * the answer, its mention outcome included. With `key`, the request
   * carries it as its idempotency key, so a retry of the same draft (a lost
   * answer) posts one comment and replays the first answer.
   */
  async addComment(body: string, kind: "comment" | "progress", key?: string, ifVersion?: number, clear_wait?: string): Promise<CommentWritten> {
    const params = { item: this.requireId(), body, kind, if_version: ifVersion, clear_wait };
    const timeline = this.timelineCount;
    const result = await this.call("add_comment", params, undefined, key === undefined ? undefined : { idempotency_key: key });
    if (this.current(timeline)) this.store.applyOwnComment(result.comment, result.comment_count, result.cursor);
    return result;
  }

  /**
   * Sets (an agent id) or clears (null) the owner. With `confirm` (the
   * daemon has `item.owner_guard`), a `conflict/already_owned` answer
   * re-reads the item and asks whether to take it from its owner; yes
   * resends with `steal`, `if_owner` (that owner) and the `if_version` the
   * answer was given for. A refusal because the owner or the version changed
   * meanwhile (`owner_mismatch`, `version_mismatch`, `already_owned`) reads
   * the item again and asks again; no leaves the item unchanged. Without
   * `confirm` every refusal rejects as before. `ifVersion` (always sent: the
   * panel captures the item's version at the pick) guards the first write;
   * a version refusal of it rejects.
   */
  async setOwner(owner: string | null, confirm: ConfirmSteal | undefined, ifVersion: number): Promise<OwnerOutcome> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const guard = { if_version: ifVersion };
    try {
      const result = await this.call("set_owner", owner === null ? { item: id, ...guard } : { item: id, owner, ...guard });
      this.written(result.item, timeline, result.cursor);
      return "done";
    } catch (error) {
      if (confirm === undefined || !(errorCode(error) === "conflict" && errorReason(error) === "already_owned")) throw error;
      return this.stealOwner(owner, confirm, error);
    }
  }

  private async stealOwner(owner: string | null, confirm: ConfirmSteal, refused: unknown): Promise<OwnerOutcome> {
    let last = refused;
    for (let asked = 0; asked < MAX_STEAL_ASKS; asked += 1) {
      // The refusal names the owner; the item as read now is at least as
      // new. Without a fresh read the card may predate the refusal.
      const fresh = await this.repull();
      if (this.disposed) throw last;
      const timeline = this.timelineCount;
      const card = this.store.card;
      // Without a fresh read, only the server's refusal is evidence of the
      // owner: the cached card may be older than it. A refusal that names no
      // owner (a version conflict) leaves nothing safe to decide on.
      let from: AgentRef | undefined;
      if (fresh) from = card?.owner;
      else if (OWNER_REASONS.has(errorReason(last) ?? "")) from = conflictOwner(last);
      else throw last;
      const version = card?.version;
      // Released meanwhile: nothing to take, and nothing to clear.
      if (from === undefined && owner === null) return "done";
      if (from !== undefined && from.id === owner) return "done";
      if (from !== undefined) {
        const yes = await confirm({ from, release: owner === null, version, again: asked > 0 });
        if (!yes || this.disposed) return "cancelled";
        // The answer was for the timeline it was asked in: versions of another are not comparable.
        if (timeline !== this.timelineCount) continue;
      }
      const params: ParamsOf<"set_owner"> = {
        item: this.requireId(),
        ...(owner === null ? {} : { owner }),
        // Unowned now: claim it only while it stays unowned.
        ...(from === undefined ? { if_owner: null } : { steal: true, if_owner: from }),
        ...(version === undefined ? {} : { if_version: version }),
      };
      try {
        const result = await this.call("set_owner", params);
        this.written(result.item, timeline, result.cursor);
        return "done";
      } catch (error) {
        if (!(errorCode(error) === "conflict" && STEAL_RETRY.has(errorReason(error) ?? ""))) throw error;
        last = error;
      }
    }
    throw last;
  }

  /** Subscribes `agents`; with `level` (manifest `item.subscription_levels`) at that level. */
  async addSubscribers(agents: string[], level?: SubscriptionLevel, ifVersion?: number): Promise<void> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("add_subscribers", { item: id, agents, if_version: ifVersion, ...(level === undefined ? {} : { level }) });
    this.written(result.item, timeline, result.cursor);
    if (level !== undefined && this.current(timeline)) for (const agent of agents) this.store.applyWrittenLevel(agent, level, result.item.version);
  }

  async setWaiting(agent: string, question: string, replace?: boolean) {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("set_waiting", { item: id, agent, question, replace, if_version: this.store.card?.version });
    this.written(result.item, timeline, result.cursor);
    return result.replaced_wait;
  }

  /**
   * Answers a structured wait (`answer_wait`, manifest feature
   * `wait.questions`): the answers, the id of the group they answer (always
   * sent: it is the guard, a replaced or cleared group refuses with
   * `conflict/wait_cleared`; no `if_version` is sent) and the draft's
   * idempotency key. The cleared card and the structured comment apply at once.
   */
  async answerWait(wait: string, answers: WaitAnswer[], key: string): Promise<void> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("answer_wait", { item: id, wait, answers }, undefined, { idempotency_key: key });
    if (!this.current(timeline)) return;
    this.written(result.item, timeline, result.cursor);
    this.store.applyOwnComment(result.comment, result.comment_count, result.cursor);
  }

  /** Clears the given wait and version, or uses the held version when no target was given. */
  async clearWaiting(target?: ClearWaitTarget): Promise<void> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const version = target === undefined ? this.store.card?.version : target.version;
    const result = await this.call("clear_waiting", { item: id, wait: target?.wait, if_version: version, force: target?.force });
    this.written(result.item, timeline, result.cursor);
  }

  /** Changes a current subscriber's level (`set_subscription_level`). */
  async setSubscriptionLevel(agent: string, level: SubscriptionLevel, ifVersion?: number): Promise<void> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("set_subscription_level", { item: id, agent, level, if_version: ifVersion });
    this.written(result.item, timeline, result.cursor);
    if (this.current(timeline)) this.store.applyWrittenLevel(agent, level, result.item.version);
  }

  async removeSubscribers(agents: string[], ifVersion?: number): Promise<void> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("remove_subscribers", { item: id, agents, if_version: ifVersion });
    this.written(result.item, timeline, result.cursor);
  }

  /**
   * A stored description revision with the previous revision's text, for
   * the "description edited" diff (read on demand, never cached: a purge
   * removes revisions).
   */
  async descriptionRevision(revision: number): Promise<{ text: string; previous: string; result: DescriptionRevisionResult }> {
    const id = this.store.id;
    if (this.disposed || id === null) throw new Error("the item is closed");
    const result = await this.call("get_description_revision", { item: id, revision });
    return { ...readDescriptionRevision(result), result };
  }

  /** Removes every stored description revision but the current text (logged as an event). */
  async purgeDescriptionRevisions(): Promise<void> {
    const id = this.requireId();
    await this.call("purge_description_revisions", { item: id });
  }

  /**
   * Marks the item a duplicate of `of` (an item ref: `<board-slug>#12` or an
   * id; manifest feature `item.relations`). `ifOwner` is the owner as the
   * panel showed it (null: unowned), so a claim or a hand-off meanwhile is
   * refused (`owner_mismatch`) instead of released unseen. The answer's card
   * and relation apply on the timeline the mark was sent in.
   */
  async markDuplicate(of: string, options: { repointDeps?: boolean; ifOwner?: IfOwner } = {}): Promise<MarkDuplicateResult> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("mark_duplicate", {
      item: id,
      of,
      ...(options.repointDeps === true ? { repoint_deps: true } : {}),
      ...(options.ifOwner !== undefined ? { if_owner: options.ifOwner } : {}),
    });
    if (this.current(timeline) && this.sameStore(result.cursor)) {
      this.store.applyWritten(result.item, undefined, cursorSeq(result.cursor));
      this.store.applyMarked(relatedOf(result.canonical), cursorSeq(result.cursor));
    }
    return result;
  }

  /**
   * Moves the task to another board (manifest feature `item.move_board`),
   * guarded by the version the dialog previewed (`conflict/version_mismatch`
   * when it changed meanwhile). `key` is the dialog's idempotency key, so a
   * retry after a lost answer replays the move instead of moving it again.
   * The answer's card (on the target board, with its new number) applies on
   * the timeline the move was sent in.
   */
  async moveBoard(move: { toBoard: string; status?: string; project?: string; message?: string; ifVersion: number }, key: string): Promise<MoveItemBoardResult> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const message = move.message?.trim();
    const result = await this.call(
      "move_item_board",
      {
        item: id,
        to_board: move.toBoard,
        ...(move.status !== undefined ? { status: move.status } : {}),
        ...(move.project !== undefined ? { project: move.project } : {}),
        ...(message ? { message } : {}),
        if_version: move.ifVersion,
      },
      undefined,
      { idempotency_key: key },
    );
    if (this.current(timeline) && this.sameStore(result.cursor)) this.store.applyWritten(result.item, undefined, cursorSeq(result.cursor));
    return result;
  }

  /**
   * Relates the item to `other` (an item ref); relating a related pair
   * changes nothing. The answer names the pair; the other task's title and
   * status come with a re-read.
   */
  async relate(other: string): Promise<RelationWritten> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("relate_items", { a: id, b: other });
    const item = this.otherEnd(result, id);
    if (item !== undefined && this.current(timeline) && this.sameStore(result.cursor)) {
      this.store.applyWrittenRelations({ added: [{ kind: "related", item }] }, cursorSeq(result.cursor));
    }
    if (this.current(timeline)) await this.repull();
    return result;
  }

  /** Unrelates the item from a related task; a pair that is not related changes nothing. */
  async unrelate(other: RelatedItem): Promise<RelationWritten> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("unrelate_items", { a: id, b: other.id });
    // Unrelated now, whether by this write or one before it (a no-op).
    if (this.current(timeline) && this.sameStore(result.cursor)) this.store.applyWrittenRelations({ removed: [{ kind: "related", item: other }] }, cursorSeq(result.cursor));
    return result;
  }

  /**
   * The board view moved this item (a drag): its answer's card, and the
   * relation a reopening cleared (`cleared_relation`), as of its cursor.
   */
  applyMoved(card: Card, cursor: string, cleared: unknown): void {
    if (this.disposed || card.id !== this.store.id || !this.sameStore(cursor)) return;
    this.store.applyWritten(card, undefined, cursorSeq(cursor));
    const relation: ClearedRelation | undefined = readClearedRelation(cleared);
    if (relation !== undefined) this.store.applyClearedRelation(relation, cursorSeq(cursor));
  }

  /** The other task of a relation write's answer, when it names it as a related item (not only by id). */
  private otherEnd(result: RelationWritten, self: string): RelatedItem | undefined {
    const relation = result.relation;
    if (relation === null || relation === undefined) return undefined;
    for (const end of [relation.a, relation.b]) {
      const item = readRelatedItem(end);
      if (item !== undefined && item.id !== self) return item;
    }
    return undefined;
  }

  /** Another task as a related item (a refusal names it by id: `duplicate_chain`), or null when unreadable. */
  async lookupTask(id: string): Promise<RelatedItem | null> {
    try {
      const result = await this.call("get_item", { item: id });
      return relatedOf(result.item);
    } catch {
      return null;
    }
  }

  private putRelated(id: string, item: Related | null, version: number, seq: number): void {
    const held = this.related.get(id);
    if (held && (version < held.version || (version === held.version && seq <= held.seq))) return;
    if (item && !item.status_category && item.status_id === held?.item?.status_id) {
      item = { ...item, status_category: held.item.status_category };
    }
    this.related.set(id, { item, version, seq, request: held?.request });
    this.store.touch();
  }

  /** Another item on this board (the project or parent), kept current by stream events. */
  relatedItem(id: string, liveGeneration = 0): Related | null | undefined {
    const held = this.related.get(id);
    if (held?.item !== undefined || held?.request?.epoch === this.epoch) return held.item;
    if (held?.failedAt === liveGeneration) return null;
    if (!this.disposed && !this.unavailable && !this.reloadPending) {
      const pending = { version: -2, seq: -1, request: { epoch: this.epoch } };
      this.related.set(id, pending);
      const current = () => pending.request.epoch === this.epoch && this.related.get(id)?.request === pending.request;
      const failed = (error?: unknown): void => {
        if (!current()) return;
        const code = errorCode(error);
        if (code === "not_found" || code === "forbidden") this.putRelated(id, null, -1, -1);
        else if (this.related.get(id) === pending) {
          // Use the generation at request start so a reconnect during the read still allows a retry.
          this.related.set(id, { version: pending.version, seq: pending.seq, failedAt: liveGeneration });
          this.store.touch();
        }
      };
      void this.call("get_item", { item: id }).then(
        ({ item, cursor }) => this.sameStore(cursor)
          ? current() && this.putRelated(id, item, item.version, cursorSeq(cursor)) : failed(),
        failed,
      );
    }
    return undefined;
  }

  retryQuestions(retryLoad: () => void): void {
    if (this.loadError !== null) retryLoad();
    else void this.repull();
  }

  /**
   * Applies a full item read and returns the exact detail it read, or false if
   * it could not apply it. The held card may already be newer than the read.
   * With `rethrow`, a failed read rejects with its error instead of false.
   */
  async repull(rethrow = false): Promise<ItemDetail | false> {
    const id = this.store.id;
    // A pending reload reads the item anyway (and replays what it missed).
    if (this.reloadPending || this.unavailable || id === null) return false;
    const epoch = this.epoch;
    const start = this.depTick;
    this.detailReads += 1;
    const read = ++this.latestRead;
    const waits = this.store.card?.waits;
    this.settledWaits = undefined;
    if (waits?.length) this.store.touch();
    let adopted = false;
    try {
      const result = await this.call("get_item", { item: id });
      if (epoch !== this.epoch || !this.sameStore(result.cursor)) return false;
      this.store.applyDetail(result.item, result.cursor);
      adopted = true;
      return result.item;
    } catch (error) {
      if (epoch === this.epoch && errorCode(error) === "not_found") {
        if (this.requiresGrant) this.markUnavailable(error);
        else {
          // Deleted meanwhile (ids are never reused): final, as its event would be.
          this.store.markDeleted();
          this.dispose();
        }
      }
      if (rethrow) throw error;
      return false;
    } finally {
      if (epoch === this.epoch && read === this.latestRead && waits?.length) {
        this.settledWaits = waits;
        this.store.touch();
      }
      this.settleDetailRead(start, adopted);
    }
  }

  /**
   * `update_item` with a change to what only `get_item` carries (links,
   * dependencies): set operations without `if_version`, so the answer's card
   * applies and the new list comes from a re-pull.
   */
  private async writeDetail(change: Pick<ParamsOf<"update_item">, "add_links" | "remove_links" | "add_dependencies" | "remove_dependencies">): Promise<void> {
    const id = this.requireId();
    const timeline = this.timelineCount;
    const result = await this.call("update_item", { item: id, ...change });
    if (!this.current(timeline)) return;
    this.store.wantText(result.item.version);
    this.written(result.item, timeline, result.cursor);
    await this.repull();
  }

  /**
   * `update_item` with a pull-request change and `if_version` (the card's
   * version: references are card fields, versioned with it). Both changes
   * are set operations, so a version conflict (another field changed) re-pulls
   * the item and retries once on the newer version; a removal whose
   * reference is gone by then is done. Nothing is retried across a reload:
   * a conflict whose re-pull finds a new timeline rejects with the conflict.
   */
  private async writePullRequests(change: { add_pull_requests?: string[]; remove_pull_requests?: string[] }, removing?: string): Promise<void> {
    for (let attempt = 0; ; attempt += 1) {
      const id = this.requireId();
      const version = this.store.card?.version;
      const timeline = this.timelineCount;
      try {
        const result = await this.call("update_item", { item: id, ...change, ...(version === undefined ? {} : { if_version: version }) });
        this.written(result.item, timeline, result.cursor);
        return;
      } catch (error) {
        if (attempt > 0 || !(errorCode(error) === "conflict" && errorReason(error) === "version_mismatch")) throw error;
        await this.repull();
        if (!this.current(timeline) || this.reloadPending) throw error;
        if (removing !== undefined && !(this.store.card?.pull_requests ?? []).includes(removing)) return;
      }
    }
  }

  private async writeField(
    change: { set_fields?: Record<string, string>; unset_fields?: string[] },
    key: string,
    expected: string | undefined,
    wanted: string | undefined,
  ): Promise<void> {
    for (let attempt = 0; ; attempt += 1) {
      const id = this.requireId();
      const card = this.store.card;
      const held = card?.fields?.[key];
      if (held === wanted) return;
      if (held !== expected) throw new FieldChangedError(key, held);
      const timeline = this.timelineCount;
      try {
        const result = await this.call("update_item", { item: id, ...change, ...(card === null ? {} : { if_version: card.version }) });
        this.written(result.item, timeline, result.cursor);
        return;
      } catch (error) {
        if (attempt > 0 || !(errorCode(error) === "conflict" && errorReason(error) === "version_mismatch")) throw error;
        await this.repull();
        if (!this.current(timeline) || this.reloadPending) throw error;
      }
    }
  }

  /**
   * Applies a write's card, only on the timeline the write was sent in: a
   * response from before a reload must not overwrite the reloaded item
   * (its version numbers are not comparable with the new timeline's).
   */
  private writtenSeq(cursor?: string): number | undefined {
    return cursor !== undefined && this.sameStore(cursor) ? cursorSeq(cursor) : undefined;
  }

  private written(card: ItemCard, timeline: number, cursor?: string): void {
    if (this.current(timeline)) this.store.applyWritten(card, undefined, this.writtenSeq(cursor));
  }

  private current(timeline: number): boolean {
    return !this.disposed && timeline === this.timelineCount;
  }

  private get unavailable(): boolean {
    return this.disposed || this.revalidation || this.failedLoad !== null || !!this.writesBlocked?.();
  }

  private get writeUnavailable(): boolean {
    return this.unavailable || !!this.readOnly?.();
  }

  /** An upload already in progress can continue through an ordinary reload. */
  private requireId(duringReload = false): string {
    if (this.readOnly?.()) throw new Error("Join the board to change this item.");
    const id = this.readId();
    if (!duringReload && this.reloadPending) throw new ReloadPendingError();
    return id;
  }

  private readId(): string {
    const id = this.store.id;
    if (id === null || this.unavailable) throw new Error("the item is closed");
    return id;
  }

  private sameStore(cursor: string): boolean {
    return this.store.storeId === null || cursorStoreId(cursor) === this.store.storeId;
  }

  /**
   * Reads the board's status names (both kinds): on every load and reload,
   * and on every status event, so renamed, added and removed statuses show
   * current names. Only the latest request's answer applies.
   */
  private async loadStatuses(): Promise<void> {
    if (this.disposed) return;
    const request = ++this.statusRequest;
    try {
      const info = await this.call("get_board", { board: this.board });
      if (request !== this.statusRequest || this.disposed) return;
      const names = new Map<string, { name: string; category: StatusCategory; role?: string }>();
      for (const status of [...info.task_statuses, ...info.project_statuses] as Status[]) names.set(status.id, status.role !== undefined ? { name: status.name, category: status.category, role: status.role } : { name: status.name, category: status.category });
      this.statusNames = names;
      this.statusRows = [...info.task_statuses, ...info.project_statuses] as Status[];
      this.store.touch();
    } catch {
      // Names fall back to "a status".
    }
  }

  private call: Rpc = (method, params, _signal, meta) => {
    if (this.disposed) return Promise.reject(new Error("the item panel is closed"));
    return this.rpc(method, params, this.abort.signal, meta);
  };


}
