import {
  cursorStoreId,
  cursorSeq,
  type StoreId,
  type Cursor,
  type EventEnvelope,
  type BoardView,
  type Paged,
  type PageToken,
  type Position,
  type AgentId,
  type Board,
  type BoardRole,
  type BoardSummary,
  type ItemKind,
  type Label,
  type LabelId,
  type ProjectId,
  type Status,
  type StatusId,
  type ItemCard,
  type ItemId,
  type Priority,
  type StatusCategory,
  isCategoryOnly,
  kindOfId,
} from "../api/types";

export interface StoreChange {
  /** The board, its status set, the signed-in agent's membership, or a reset. */
  board: boolean;
  /** The label catalog (cards re-render their chips from it). */
  labels: boolean;
  /** The task view's list of the board's projects (the project filter). */
  projects: boolean;
  columns: ReadonlySet<StatusId>;
  cards: ReadonlySet<ItemId>;
}

export interface PageRequest {
  generation: number;
  after: PageToken;
}

export interface RerankRequest {
  generation: number;
}

export interface EventEffect {
  rerank?: RerankRequest & { status: StatusId };
  reload: boolean;
  /**
   * The board's instructions changed: events carry the board without the
   * text (ARCHITECTURE §5), so the caller re-pulls it with `get_board`.
   */
  refreshBoard: boolean;
}

/** A project as the task view's project filter lists it. */
export interface ProjectOption {
  id: ProjectId;
  number: number;
  title: string;
  version: number;
}

/** Counters carry absolute values and never bump `version` (ARCHITECTURE §5). */
export type CounterName = "comment_count" | "child_count" | "open_child_count" | "task_count" | "open_task_count" | "attachment_count" | "dep_count" | "open_deps";
const COUNTERS: readonly CounterName[] = ["comment_count", "child_count", "open_child_count", "task_count", "open_task_count", "attachment_count", "dep_count", "open_deps"];

function dependencyCounter(counter: CounterName): counter is "dep_count" | "open_deps" {
  return counter === "dep_count" || counter === "open_deps";
}

export interface MoveTicket {
  readonly token: symbol;
  readonly task: ItemId;
  readonly original: ItemCard;
  readonly sourceIndex: number;
  readonly wasPlaced: boolean;
  readonly sourceStatus: StatusId;
  readonly targetStatus: StatusId;
  /**
   * Both columns' request generations when the move began. If either changed
   * (a re-rank or a rebuilt column) before a rollback, the saved rank no
   * longer means anything there.
   */
  readonly sourceGeneration: number;
  readonly targetGeneration: number;
  /** Where the move showed the card in the target column (its last known place there). */
  targetIndex: number;
}

/**
 * What a rollback did: put the card back (`restored`), put the columns into
 * the refresh state for the caller to re-pull (`refresh`), or nothing because
 * a newer version won (`none`).
 */
export interface Rollback {
  outcome: "restored" | "refresh" | "none";
  refresh: Array<RerankRequest & { status: StatusId }>;
}

interface ColumnState {
  ids: ItemId[];
  total: number;
  next: PageToken | undefined;
  loading: boolean;
  generation: number;
  /**
   * `column_reranked` invalidated every rank held for this column. The old
   * order stays on screen (it is self-consistent) until a fresh first page
   * replaces it; nothing is placed into it meanwhile.
   */
  stale: boolean;
  /** Consecutive failed page (or re-pull) requests. */
  failures: number;
  /** No automatic page request before this time (ms since the epoch). */
  retryAt: number;
  /** Automatic paging gave up; only a manual retry requests again. */
  failed: boolean;
  /**
   * The highest (rank, id) the pages of this generation covered, whether or not
   * the store kept each row (the column's start is the low end). A card at or
   * below it belongs in `ids`; one above it waits for a page.
   */
  bound: Pick<ItemCard, "rank" | "id"> | undefined;
}

function newColumn(generation: number, total = 0, next?: PageToken): ColumnState {
  return { ids: [], total, next, loading: false, generation, stale: false, failures: 0, retryAt: 0, failed: false, bound: undefined };
}

/** The counter map's entry for one item: each counter's value and the seq of its event. */
type CounterEntry = Partial<Record<CounterName, { value: number; seq: number }>>;

/** As of which seq a held card's counters are known. */
type CardCounterSeq = Record<CounterName, number>;

function counterSeqs(seq: number): CardCounterSeq {
  return { comment_count: seq, child_count: seq, open_child_count: seq, task_count: seq, open_task_count: seq, attachment_count: seq, dep_count: seq, open_deps: seq };
}

/** An `owner_activity` event for an item whose card is not held yet. */
interface PendingActivity {
  owner: AgentId;
  at: number;
  seq: number;
}

interface MoveOverlay {
  task: ItemId;
  sourceStatus: StatusId;
  targetStatus: StatusId;
  resultSeq: number | undefined;
}

const EMPTY_IDS: readonly ItemId[] = Object.freeze([]);

function compareStrings(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

function compareCards(left: Pick<ItemCard, "rank" | "id">, right: Pick<ItemCard, "rank" | "id">): number {
  return compareStrings(left.rank, right.rank) || compareStrings(left.id, right.id);
}

function lowerBound(ids: readonly ItemId[], card: Pick<ItemCard, "rank" | "id">, cards: Map<ItemId, ItemCard>): number {
  let low = 0;
  let high = ids.length;
  while (low < high) {
    const middle = low + Math.floor((high - low) / 2);
    const other = cards.get(ids[middle] ?? "");
    if (other !== undefined && compareCards(other, card) < 0) low = middle + 1;
    else high = middle;
  }
  return low;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function readItem(value: unknown): ItemCard | undefined {
  if (!isRecord(value)) return undefined;
  if (
    typeof value.id !== "string" ||
    typeof value.board_id !== "string" ||
    (value.kind !== "task" && value.kind !== "project") ||
    typeof value.number !== "number" ||
    typeof value.title !== "string" ||
    typeof value.status_id !== "string" ||
    typeof value.rank !== "string" ||
    typeof value.version !== "number"
  ) return undefined;
  // Counters default when omitted (`#[serde(default)]`).
  return typeof value.comment_count === "number"
    ? (value as unknown as ItemCard)
    : ({ ...value, comment_count: 0 } as unknown as ItemCard);
}

function readBoardSummary(value: unknown): BoardSummary | undefined {
  if (!isRecord(value)) return undefined;
  if (
    typeof value.id !== "string" ||
    typeof value.slug !== "string" ||
    typeof value.name !== "string" ||
    typeof value.version !== "number"
  ) return undefined;
  return value as unknown as BoardSummary;
}

function readLabel(value: unknown): Label | undefined {
  if (!isRecord(value)) return undefined;
  if (typeof value.id !== "string" || typeof value.name !== "string" || typeof value.version !== "number") return undefined;
  return value as unknown as Label;
}

/**
 * The card with `status_category` set to `category` (removed when absent):
 * the projected category goes with the card's status, so a card placed in
 * another column (an optimistic move, a rollback) carries that column's.
 */
function withCategory(card: ItemCard, category: StatusCategory | undefined): ItemCard {
  if (category === undefined) {
    const { status_category: _category, ...rest } = card;
    return rest;
  }
  return { ...card, status_category: category };
}

/** The card fields the store keeps: an item detail's description, links and relation lists are dropped. */
export function cardOf(item: ItemCard & { description?: unknown; links?: unknown; dependencies?: unknown; subscribers?: unknown; relations?: unknown }): ItemCard {
  const { description: _description, links: _links, dependencies: _dependencies, subscribers: _subscribers, relations: _relations, ...card } = item;
  return card;
}

function numberField(record: Record<string, unknown>, key: string): number | undefined {
  const value = record[key];
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function stringField(record: Record<string, unknown>, key: string): string | undefined {
  const value = record[key];
  return typeof value === "string" ? value : undefined;
}

/** The status a task left on its source board, from an `item_board_changed`'s status change. */
function sourceStatus(data: Record<string, unknown>): StatusId | undefined {
  if (!Array.isArray(data.changes)) return undefined;
  for (const change of data.changes) {
    if (isRecord(change) && change.field === "status" && isRecord(change.from)) return stringField(change.from, "id");
  }
  return undefined;
}

/**
 * A bytewise-only rank used while a move is optimistic. Real ranks are ASCII
 * base-62, leaving NUL and DEL available as temporary separators.
 */
export function provisionalRank(left?: string, right?: string): string {
  if (left === undefined && right === undefined) return "U";
  if (left === undefined) return "\u0000";
  if (right === undefined) return `${left}\u007f`;
  if (left >= right) throw new RangeError("rank neighbours are not ordered");
  return `${left}\u0000`;
}

type KnownRole = "admin" | "member";

/** A wire role as the UI treats it: anything but `admin` is a member. */
function knownRole(role: BoardRole): KnownRole {
  return role === "admin" ? "admin" : "member";
}

export class BoardStore {
  private currentStoreId: StoreId | null = null;
  private currentTimeline = 0;
  private currentCursor: Cursor | null = null;
  private currentLastSeq = 0;
  private currentBoard: Board | null = null;
  /**
   * True when the store was initialised from a `BoardSummary` only (no full
   * snapshot yet).  Synthetic statuses built for each `status_category` seen
   * in unified-column pages exist only while this flag is set; `applySnapshot`
   * clears it via `clearBoardData`.
   */
  private lightInit = false;
  /** True once real statuses (from `applySnapshot` or `list_statuses`) are loaded. */
  private realStatuses = false;
  private currentBoardDeleted = false;
  private currentBoardUnavailable = false;
  /** The `instructions_version` the held instructions text belongs to. */
  private instructionsTextVersion = 0;
  private labelById = new Map<LabelId, Label>();
  /** Labels known deleted (ids are never reused): no older event or answer brings one back. */
  private labelGone = new Set<LabelId>();
  private labelOrder: Label[] | null = [];
  /** Whether the signed-in agent is a member: null until known. */
  private currentMember: boolean | null = null;
  /** The seq the membership is known as of (an event's, or a read's cursor). */
  private memberSeq = -1;
  /**
   * The signed-in agent's role while it is a member (`board.roles`): null
   * while unknown, when not a member, or when the daemon has no roles.
   */
  private currentRole: KnownRole | null = null;
  /**
   * The seq the role is known as of. It is kept apart from `memberSeq`
   * because `join_board`'s answer states membership but no role: a role
   * event older than that answer must still apply.
   */
  private roleSeq = -1;
  /** The last read of the signed-in agent's membership failed (`setMembershipFailed`). */
  private currentMembershipFailed = false;
  /**
   * The held membership and role were carried over a reset snapshot of the
   * same store (their seqs forgotten) and no read or event of the new
   * timeline has confirmed them yet.
   */
  private membershipCarried = false;
  private projectById = new Map<ProjectId, ProjectOption>();
  private projectTombstones = new Set<ProjectId>();
  private projectOrder: ProjectOption[] | null = [];
  private statusById = new Map<StatusId, Status>();
  private statusOrder: Status[] = [];
  private columns = new Map<StatusId, ColumnState>();
  private cards = new Map<ItemId, ItemCard>();
  private cardCounterSeq = new Map<ItemId, CardCounterSeq>();
  private readonly recountSeq = new Map<ItemId, number>();
  private tombstones = new Set<ItemId>();
  /**
   * Tasks that moved to another board (`item_board_changed`'s departure), by
   * the card's version after the move. Unlike a tombstone this is not for
   * ever: the task may move back (an arrival, at a newer version). Until
   * then, no card at that version or older (a page or answer read before the
   * move) brings it back.
   */
  private departed = new Map<ItemId, number>();
  /**
   * Source of every column's request generation. It never restarts, not even
   * across snapshots, so a page requested against a column that a reset has
   * since rebuilt can never match the rebuilt column's generation.
   */
  private generations = 0;
  private currentOutOfSync = false;
  private currentReloading = false;
  /** Held cards whose rank predates a `column_reranked` of their column. */
  private staleRank = new Set<ItemId>();
  private counters = new Map<ItemId, CounterEntry>();
  /**
   * As of which seq each held card's `owner_active_at` is known: the source
   * the card came from, or a newer `owner_activity` event applied to it.
   * The field moves without a version bump, so it is reconciled by seq.
   */
  private activitySeq = new Map<ItemId, number>();
  /** `owner_activity` events for items whose card is not held yet (applied when it arrives). */
  private pendingActivity = new Map<ItemId, PendingActivity>();
  private unplacedById = new Map<ItemId, StatusId>();
  private unplacedByStatus = new Map<StatusId, Set<ItemId>>();
  private overlays = new Map<symbol, MoveOverlay>();
  private overlaySeqs: number[] = [];
  private overlaysBySeq = new Map<number, Set<symbol>>();
  private overlayTotals = new Map<StatusId, number>();
  private pendingByTask = new Map<ItemId, symbol>();
  /**
   * Cards still shown at an optimistic move's provisional placement, by the
   * move's token. Any accepted page, event or response replaces the card and
   * ends it; counter updates do not. Version alone cannot tell: a refreshed
   * page may hold the same version at a fresh rank.
   */
  private provisional = new Map<ItemId, symbol>();
  /**
   * Optimistic priority sets (the quick picker), by item: the card shows
   * `priority` while its write is in flight; `base` is the newest priority
   * the server is known to hold, put back when the write settles.
   */
  private priorityShown = new Map<ItemId, { token: symbol; priority: Priority; base: Priority }>();

  /**
   * Ends a move's provisional marker, but only if it is still that move's: a
   * later move of the same card owns the marker now, and a late response of
   * the earlier move must not clear it (or that move's rollback is skipped).
   */
  private releaseProvisional(task: ItemId, token: symbol): void {
    if (this.provisional.get(task) === token) this.provisional.delete(task);
  }
  private readonly listeners = new Set<(change: StoreChange) => void>();
  private readonly mapLimit: number;
  private batchDepth = 0;
  private changedBoard = false;
  private changedLabels = false;
  private changedProjects = false;
  private changedColumns = new Set<StatusId>();
  private changedCards = new Set<ItemId>();
  private forceNotify = false;
  private overflow = false;
  /** Cards the store does not hold whose `item_updated` came without a status category: read, not stored. */
  private incomplete = new Set<ItemId>();
  /** The newest version seen in an incomplete event for a card the store does not hold: an older card is not stored. */
  private floor = new Map<ItemId, number>();
  /** The item kind this view shows; events about the other kind's items are skipped. */
  readonly kind: ItemKind;
  /** The signed-in agent, whose membership events the view follows. */
  readonly self: AgentId | null;
  /** The daemon announces `board.roles`: without it no role is ever known, so nothing is hidden. */
  readonly roles: boolean;

  constructor(mapLimit = 50_000, kind: ItemKind = "task", self: AgentId | null = null, roles = false) {
    this.mapLimit = mapLimit;
    this.kind = kind;
    this.self = self;
    this.roles = roles;
  }

  subscribe(fn: (change: StoreChange) => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  get storeId(): StoreId | null { return this.currentStoreId; }
  get cursor(): Cursor | null { return this.currentCursor; }
  get lastSeq(): number { return this.currentLastSeq; }
  get boardDeleted(): boolean { return this.currentBoardDeleted; }
  get boardUnavailable(): boolean { return this.currentBoardUnavailable; }
  /** A snapshot load failed and the board may be stale. */
  get outOfSync(): boolean { return this.currentOutOfSync; }
  /** A snapshot load is in flight while the held snapshot stays on screen. */
  get reloading(): boolean { return this.currentReloading; }
  /** True while the store was seeded from a `BoardSummary` only (no full snapshot yet). */
  get hasLightInit(): boolean { return this.lightInit; }
  /** True once real board statuses have been loaded (snapshot or light `list_statuses`). */
  get hasRealStatuses(): boolean { return this.realStatuses; }
  /** Whether the signed-in agent is a member of the board; null until known. */
  get member(): boolean | null { return this.currentMember; }
  /**
   * Whether the signed-in agent is a board admin: null while unknown (and
   * always without `board.roles`), so admin-only controls stay offered and
   * the daemon decides; false only for a known non-admin.
   */
  get admin(): boolean | null {
    // Without roles a non-member's purge is still the daemon's call (an item owner who left may purge).
    if (!this.roles) return null;
    if (this.currentMember === false) return false;
    return this.currentRole === null ? null : this.currentRole === "admin";
  }
  /**
   * The last read of the signed-in agent's membership failed and nothing
   * since has said what it is (with `board.roles`, the role too): the view
   * shows the failure with a Retry instead of leaving the role silently
   * unknown. False while a read is in flight.
   */
  get membershipFailed(): boolean {
    if (!this.currentMembershipFailed) return false;
    if (this.currentMember === null || this.membershipCarried) return true;
    return this.roles && this.currentMember && this.currentRole === null;
  }

  /** @internal A membership read failed (`true`) or is starting again (`false`). */
  setMembershipFailed(failed: boolean): void {
    if (this.currentMembershipFailed === failed) return;
    this.batch(() => {
      this.currentMembershipFailed = failed;
      this.changedBoard = true;
    });
  }
  /** The board's move policy; absent or unknown reads as `any`. */
  get movePolicy(): "any" | "owner" {
    return this.currentBoard?.move_policy === "owner" ? "owner" : "any";
  }

  board(): Board | null { return this.currentBoard; }
  /**
   * Whether the held instructions text is older than the held
   * `instructions_version`: a `board_updated` event announced new
   * instructions and no read has brought their text yet.
   */
  instructionsStale(): boolean {
    return this.currentBoard !== null && this.currentBoard.instructions_version > this.instructionsTextVersion;
  }
  label(id: LabelId): Label | undefined { return this.labelById.get(id); }
  /** The label catalog, by name. */
  labels(): readonly Label[] {
    this.labelOrder ??= [...this.labelById.values()].sort((a, b) => compareStrings(a.name.toLowerCase(), b.name.toLowerCase()) || compareStrings(a.id, b.id));
    return this.labelOrder;
  }
  /** The board's projects (task view only), by number. */
  projects(): readonly ProjectOption[] {
    this.projectOrder ??= [...this.projectById.values()].sort((a, b) => a.number - b.number);
    return this.projectOrder;
  }
  project(id: ProjectId): ProjectOption | undefined { return this.projectById.get(id); }
  /**
   * Whether `id` is known to be deleted: an event said so. Absence from the
   * project list proves nothing, because the list is read in pages that a
   * concurrent status reorder can shift.
   */
  projectGone(id: ProjectId): boolean {
    return this.projectTombstones.has(id);
  }
  statuses(): readonly Status[] { return this.statusOrder; }
  status(id: StatusId): Status | undefined { return this.statusById.get(id); }
  columnIds(id: StatusId): readonly ItemId[] { return this.columns.get(id)?.ids ?? EMPTY_IDS; }
  /**
   * Every held card in `status`: the column's loaded range, then the cards
   * held past it (a later page's, or one an event or a fetch brought), in no
   * particular order. The unified view's server order shows them: its own
   * pages, not this column's, say which are in order.
   */
  heldIds(id: StatusId): readonly ItemId[] {
    const placed = this.columnIds(id);
    const unplaced = this.unplacedByStatus.get(id);
    if (unplaced === undefined || unplaced.size === 0) return placed;
    const out = [...placed];
    for (const held of unplaced) if (this.cards.get(held)?.status_id === id) out.push(held);
    return out;
  }
  total(id: StatusId): number {
    return (this.columns.get(id)?.total ?? 0) + (this.overlayTotals.get(id) ?? 0);
  }
  hasMore(id: StatusId): boolean { return this.columns.get(id)?.next !== undefined; }
  /**
   * Whether the board view hides the column: the board's Duplicate status
   * (phase 16, by role) while its authoritative total (the snapshot's,
   * adjusted by events; never an optimistic move) is 0, whatever the filters.
   */
  hidesColumn(id: StatusId): boolean {
    return this.statusById.get(id)?.role === "duplicate" && (this.columns.get(id)?.total ?? 0) <= 0;
  }
  /** The column's ranks were invalidated and its fresh first page has not arrived yet. */
  isStale(id: StatusId): boolean { return this.columns.get(id)?.stale ?? false; }
  /** Automatic paging gave up after repeated failures; a manual retry is needed. */
  pageError(id: StatusId): boolean { return this.columns.get(id)?.failed ?? false; }
  /** Consecutive failed requests for the column (pages or its re-pull). */
  failures(id: StatusId): number { return this.columns.get(id)?.failures ?? 0; }
  isLoading(id: StatusId): boolean { return this.columns.get(id)?.loading ?? false; }
  card(id: ItemId): ItemCard | undefined { return this.cards.get(id); }
  isPending(id: ItemId): boolean { return this.pendingByTask.has(id); }

  /**
   * Seeds filtered query cards using the full placement path so a card's
   * column position is correct when the filter clears. The page cursor seq
   * is used as the placement rank reference, matching the column-page
   * contract.
   */
  seedHeldCards(cards: readonly ItemCard[], cursor: Cursor): void {
    if (cards.length === 0) return;
    const seq = cursorSeq(cursor);
    this.batch(() => {
      for (const item of cards) {
        this.mergeCard(cardOf(item), seq, this.staleRank.has(item.id));
      }
    });
  }

  /** @internal */
  /**
   * The timeline the store's seqs belong to: bumped by a snapshot from another
   * store or one taken after a reset (`reset`: a stream reset or
   * `snapshot_required`; a backup restore keeps the store id and can rewind
   * seqs), never by a reload within one timeline. Views keeping their own
   * seq-ordered state start over when it changes.
   */
  get timeline(): number { return this.currentTimeline; }

  /** @internal `reset`: taken after a stream reset or `snapshot_required`, so possibly another timeline of the same store. */
  applySnapshot(snapshot: BoardView, reset: boolean | "unavailable" = false): void {
    this.batch(() => {
      this.clearBoardData();
      const storeId = cursorStoreId(snapshot.cursor);
      // Membership seqs are comparable only within one timeline, so a new
      // one forgets them. The membership and role themselves survive a reset
      // snapshot of the same store, carried until the read that follows every
      // snapshot (or an event of the new timeline) confirms or replaces them:
      // a transient re-read must not make a known admin's role unknown (the
      // settings page would close its editors). Another store or lost access
      // needs fresh membership proof instead.
      if (storeId !== this.currentStoreId || reset) {
        this.currentTimeline += 1;
        if (storeId !== this.currentStoreId || reset === "unavailable") {
          this.currentMember = null;
          this.currentRole = null;
          this.membershipCarried = false;
        } else {
          this.membershipCarried = this.currentMember !== null;
        }
        this.memberSeq = -1;
        this.roleSeq = -1;
      }
      this.currentBoard = snapshot.board;
      this.instructionsTextVersion = snapshot.board.instructions_version;
      this.currentStoreId = storeId;
      this.currentCursor = snapshot.cursor;
      this.currentLastSeq = cursorSeq(snapshot.cursor);
      this.currentBoardDeleted = false;
      this.currentBoardUnavailable = false;
      this.currentOutOfSync = false;
      this.currentReloading = false;
      for (const label of snapshot.labels ?? []) this.labelById.set(label.id, label);

      const ordered = [...snapshot.columns].sort((a, b) => a.status.position - b.status.position);
      for (const column of ordered) {
        this.statusById.set(column.status.id, column.status);
        this.columns.set(column.status.id, newColumn(this.nextGeneration(), column.total, column.next));
      }
      this.statusOrder = ordered.map((column) => column.status);
      this.realStatuses = true;

      for (const column of ordered) {
        const state = this.columns.get(column.status.id);
        if (state === undefined) continue;
        for (const item of column.items) {
          if (this.tombstones.has(item.id)) continue;
          const card = this.patchFromCounterMap(item, this.currentLastSeq, undefined);
          this.cards.set(card.id, card);
          this.cardCounterSeq.set(card.id, counterSeqs(this.currentLastSeq));
          this.activitySeq.set(card.id, this.currentLastSeq);
          state.ids.push(card.id);
          this.changedCards.add(card.id);
          if (state.bound === undefined || compareCards(card, state.bound) > 0) state.bound = { rank: card.rank, id: card.id };
        }
        this.changedColumns.add(column.status.id);
      }
    });
  }

  private clearBoardData(): void {
    for (const id of this.cards.keys()) this.changedCards.add(id);
    for (const id of this.columns.keys()) this.changedColumns.add(id);
    this.changedBoard = true;
    this.changedLabels = true;
    this.changedProjects = true;
    this.lightInit = false;
    this.realStatuses = false;
    this.labelGone.clear();
    this.statusById.clear();
    this.statusOrder = [];
    this.columns.clear();
    this.cards.clear();
    this.cardCounterSeq.clear();
    this.recountSeq.clear();
    this.tombstones.clear();
    this.departed.clear();
    this.staleRank.clear();
    this.counters.clear();
    this.activitySeq.clear();
    this.pendingActivity.clear();
    this.unplacedById.clear();
    this.unplacedByStatus.clear();
    this.overlays.clear();
    this.overlaySeqs = [];
    this.overlaysBySeq.clear();
    this.overlayTotals.clear();
    this.pendingByTask.clear();
    this.provisional.clear();
    this.priorityShown.clear();
    this.labelById.clear();
    this.labelOrder = null;
    // The task view re-reads the board's projects after every snapshot.
    this.projectById.clear();
    this.projectTombstones.clear();
    this.projectOrder = null;
    this.overflow = false;
    this.incomplete.clear();
    this.floor.clear();
  }

  /**
   * @internal Seeds the store from a `BoardSummary` and a cursor from a
   * `get_unified_column` page, so `applyForeignCards` can run before a full
   * snapshot lands.  Does nothing once the store already has an id.
   * Sets `lightInit = true`; `applySnapshot` clears it via `clearBoardData`.
   */
  applyLightBoard(summary: BoardSummary, cursor: Cursor, role?: BoardRole): void {
    if (this.currentStoreId !== null) return;
    const storeId = cursorStoreId(cursor);
    this.batch(() => {
      this.currentTimeline += 1;
      this.currentStoreId = storeId;
      this.currentCursor = cursor;
      this.currentLastSeq = cursorSeq(cursor);
      this.currentBoard = { ...summary, instructions: "" };
      this.instructionsTextVersion = 0;
      this.currentBoardDeleted = false;
      this.currentBoardUnavailable = false;
      this.currentOutOfSync = false;
      this.currentReloading = false;
      this.lightInit = true;
      this.changedBoard = true;
    });
    if (role !== undefined && this.self !== null) {
      this.applyMembership(true, cursorSeq(cursor), role);
    }
  }

  /**
   * Synthetic label for a status created in light mode so `keyOf` and
   * `unifiedColumn` work before the board's full snapshot loads.
   * The names match the category display labels so `statusNote` returns
   * `undefined` (no note needed) for these statuses.
   */
  private static readonly SYNTHETIC_STATUS_NAMES: Readonly<Record<string, string>> = {
    backlog: "Backlog", queued: "Queued", active: "Active",
    review: "Review", blocked: "Blocked", done: "Done", unknown: "Unknown",
  };

  /**
   * Creates a minimal synthetic `Status` and its column when in light-init
   * mode and the status is not yet known.  Safe to call repeatedly for the
   * same `statusId` (no-op once the entry exists).
   */
  private ensureLightStatus(statusId: StatusId, category: StatusCategory, boardId: string): void {
    if (!this.lightInit || this.statusById.has(statusId)) return;
    const name = BoardStore.SYNTHETIC_STATUS_NAMES[category] ?? "Unknown";
    const synthetic: Status = { id: statusId, board_id: boardId, kind: "task", name, category, position: 0 };
    this.statusById.set(statusId, synthetic);
    this.statusOrder = [...this.statusOrder, synthetic];
    this.columns.set(statusId, newColumn(this.nextGeneration(), 0, undefined));
    this.changedBoard = true;
    this.markColumn(statusId);
  }

  /**
   * @internal Replaces synthetic statuses with the board's real `list_statuses`
   * catalog while in light-init mode, preserving all held cards and columns.
   */
  applyLightStatuses(statuses: readonly Status[]): void {
    if (!this.lightInit) return;
    const ordered = [...statuses].sort((a, b) => a.position - b.position);
    this.batch(() => {
      this.statusById.clear();
      for (const status of ordered) {
        this.statusById.set(status.id, status);
        if (!this.columns.has(status.id)) {
          this.columns.set(status.id, newColumn(this.nextGeneration(), 0, undefined));
        }
        this.markColumn(status.id);
      }
      this.statusOrder = ordered;
      this.realStatuses = true;
      this.changedBoard = true;
    });
  }

  /**
   * @internal Populates the board's label catalog from `list_labels` while in
   * light-init mode so card label chips and hover titles render accurately.
   */
  applyLightLabels(labels: readonly Label[]): void {
    if (!this.lightInit) return;
    this.batch(() => {
      for (const label of labels) {
        if (!this.labelGone.has(label.id)) this.labelById.set(label.id, label);
      }
      this.labelOrder = null;
      this.changedLabels = true;
    });
  }

  /**
   * @internal The board as `get_board` or `join_board` returned it (with its
   * instructions). Applied unless the held board is strictly newer. A newer
   * held board can come from a `board_updated` event, which carries no
   * instructions text; an older read at the held `instructions_version` still
   * has the current text, so that text is kept and the newer metadata stays.
   */
  applyBoard(board: Board): void {
    const current = this.currentBoard;
    if (current === null || current.id !== board.id) return;
    if (board.version < current.version) {
      if (board.instructions_version !== current.instructions_version) return;
      this.batch(() => {
        this.instructionsTextVersion = board.instructions_version;
        if (board.instructions !== current.instructions) this.currentBoard = { ...current, instructions: board.instructions };
        this.changedBoard = true;
      });
      return;
    }
    if (board.version === current.version && board.instructions_version < current.instructions_version) return;
    this.batch(() => {
      this.currentBoard = board;
      this.instructionsTextVersion = board.instructions_version;
      this.changedBoard = true;
    });
  }

  /**
   * @internal The signed-in agent's membership as of `seq`: a `list_members`
   * read or a `join_board` result (their cursors), or a membership event.
   * Older knowledge than what is held is dropped.
   */
  applyMembership(member: boolean, seq: number, role?: BoardRole): void {
    const membershipNewer = seq >= this.memberSeq;
    const roleNewer = role !== undefined && seq >= this.roleSeq;
    if (!membershipNewer && !roleNewer) return;
    this.membershipCarried = false;
    const nextMember = membershipNewer ? member : this.currentMember;
    let nextRole = this.currentRole;
    if (roleNewer) {
      nextRole = knownRole(role);
      this.roleSeq = seq;
    } else if (membershipNewer && member && this.currentMember === false) {
      // A join without a stated role (`join_board`'s answer) makes a known
      // non-member a plain member, as joiners are; the role's seq is left
      // alone, so an older role event still applies.
      nextRole = "member";
    }
    if (membershipNewer) this.memberSeq = seq;
    if (!this.roles || nextMember !== true) nextRole = null;
    if (this.currentMember === nextMember && this.currentRole === nextRole) return;
    this.batch(() => {
      this.currentMember = nextMember;
      this.currentRole = nextRole;
      this.changedBoard = true;
    });
  }

  /** @internal The membership and role knowledge held now, to pass to `markNotMember` or `markNotAdmin` later. */
  get membershipMark(): number { return Math.max(this.memberSeq, this.roleSeq); }

  /**
   * @internal A write sent when membership knowledge was at `mark` was refused
   * with `conflict/not_a_member`. The refusal carries no cursor, so it wins
   * only over knowledge at least as old as the write: a membership event that
   * arrived after the write was sent is newer (had the agent joined before
   * the daemon refused the write, it would not have been refused).
   */
  markNotMember(mark: number): void {
    if (this.memberSeq > mark || this.currentMember === false) return;
    this.membershipCarried = false;
    this.batch(() => {
      this.currentMember = false;
      this.currentRole = null;
      this.changedBoard = true;
    });
  }

  /**
   * @internal A write sent when membership knowledge was at `mark` was refused
   * because only a board admin (or the owner) may do it (`forbidden/
   * admin_required`, `conflict/owner_only`): the agent is not an admin. Like
   * `markNotMember`, newer knowledge wins (a promotion event after the send).
   */
  markNotAdmin(mark: number): void {
    if (!this.roles || this.roleSeq > mark || this.currentMember === false || this.currentRole === "member") return;
    this.membershipCarried = false;
    this.batch(() => {
      this.currentRole = "member";
      this.changedBoard = true;
    });
  }

  /** @internal A label as a write answered it (the settings page): by version, like its events. */
  applyLabel(label: Label): void {
    this.batch(() => this.mergeLabel(label));
  }

  /** @internal A label this view deleted: gone at once, and no older event brings it back. */
  dropLabel(id: LabelId): void {
    this.batch(() => this.deleteLabel(id));
  }

  private mergeLabel(label: Label): void {
    const held = this.labelById.get(label.id);
    if (this.labelGone.has(label.id) || (held !== undefined && label.version <= held.version)) return;
    this.labelById.set(label.id, label);
    this.labelOrder = null;
    this.changedLabels = true;
  }

  private deleteLabel(id: LabelId): void {
    this.labelGone.add(id);
    if (!this.labelById.delete(id)) return;
    this.labelOrder = null;
    this.changedLabels = true;
  }

  /** @internal A page of the board's projects (`list_items { kind: project }`), for the task view's filter. */
  applyProjects(projects: readonly ItemCard[]): void {
    this.batch(() => {
      for (const project of projects) this.mergeProject(project);
    });
  }

  private mergeProject(item: ItemCard): void {
    if (item.kind !== "project" || this.projectTombstones.has(item.id)) return;
    const held = this.projectById.get(item.id);
    if (held !== undefined && held.version >= item.version) return;
    this.projectById.set(item.id, { id: item.id, number: item.number, title: item.title, version: item.version });
    this.projectOrder = null;
    this.changedProjects = true;
  }

  private deleteProject(id: ProjectId): void {
    if (this.projectTombstones.has(id)) return;
    this.projectTombstones.add(id);
    // Notify even when the list had not read it yet: a filter may name it.
    this.changedProjects = true;
    if (this.projectById.delete(id)) this.projectOrder = null;
  }

  /** @internal Applies one already-filtered event and returns any column re-pull. */
  applyEvent(event: EventEnvelope): EventEffect {
    if (!Number.isSafeInteger(event.seq) || event.seq < 0 || event.seq <= this.currentLastSeq) {
      return { reload: false, refreshBoard: false };
    }

    let rerank: (RerankRequest & { status: StatusId }) | undefined;
    let reload = false;
    let refreshBoard = false;
    this.batch(() => {
      this.currentLastSeq = event.seq;
      this.forceNotify = true;
      const data = isRecord(event.data) ? event.data : {};
      const partialCounts = data.dependency_counts_omitted === true;
      const eventCard = () => readItem(data.item);
      const needsCounts = (item: ItemCard) => partialCounts && item.kind === "task" && !this.cards.has(item.id);
      const readCard = (item: ItemCard) => {
        if (!this.mayHold(item)) return;
        this.incomplete.add(item.id);
        this.floor.set(item.id, Math.max(this.floor.get(item.id) ?? 0, item.version));
        if (this.floor.size > this.mapLimit) this.overflow = true;
      };
      const mergeReady = (item: ItemCard) => {
        if (needsCounts(item)) readCard(item);
        else this.mergeCard(item, event.seq, false, true, partialCounts);
      };
      /** Whether an item of `kind` belongs to this view; the other kind's items only feed the project list. */
      const ours = (kind: unknown): boolean => kind === undefined || kind === this.kind;

      switch (event.kind) {
        case "board_updated": {
          const summary = readBoardSummary(data.board);
          const current = this.currentBoard;
          if (summary === undefined || current === null || summary.id !== current.id || summary.version <= current.version) break;
          const fields = Array.isArray(data.fields) ? data.fields : [];
          const instructionsVersion = numberField(data, "instructions_version") ?? summary.instructions_version;
          this.currentBoard = { ...summary, instructions: current.instructions, instructions_version: instructionsVersion };
          this.changedBoard = true;
          refreshBoard = fields.includes("instructions") || instructionsVersion !== current.instructions_version;
          break;
        }
        case "board_deleted": {
          const boardId = stringField(data, "board_id");
          if (boardId === undefined || boardId === this.currentBoard?.id) {
            this.currentBoardDeleted = true;
            this.changedBoard = true;
          }
          break;
        }
        case "member_joined":
        case "member_left": {
          const agent = isRecord(data.agent) ? stringField(data.agent, "id") : undefined;
          // Joiners are members (the creator's admin role predates any view of the board).
          const role = typeof data.role === "string" ? (data.role as BoardRole) : "member";
          if (agent !== undefined && agent === this.self) this.applyMembership(event.kind === "member_joined", event.seq, role);
          break;
        }
        case "member_role_changed": {
          const agent = isRecord(data.agent) ? stringField(data.agent, "id") : undefined;
          const role = stringField(data, "role");
          // A role change is a member's: it implies membership.
          if (agent !== undefined && agent === this.self && role !== undefined) this.applyMembership(true, event.seq, role as BoardRole);
          break;
        }
        case "status_created":
        case "status_updated":
        case "statuses_reordered":
        case "status_deleted": {
          // A change to the column set is a rare admin operation: reload the
          // whole board (the reset path) instead of patching columns. The
          // reload discards every pending optimistic move, and the board epoch
          // drops their late results, so no move into a deleted column can
          // leave its item hidden. A deleted status's items arrive in their
          // new column with the snapshot. The other kind's set is not shown.
          const kind = isRecord(data.status) ? data.status.kind : data.kind;
          if (ours(kind)) reload = true;
          break;
        }
        case "column_reranked": {
          const statusId = stringField(data, "status_id");
          const column = statusId === undefined ? undefined : this.columns.get(statusId);
          if (statusId !== undefined && column !== undefined) rerank = this.invalidateColumn(statusId, column);
          break;
        }
        case "label_created":
        case "label_updated": {
          const label = readLabel(data.label);
          if (label !== undefined) this.mergeLabel(label);
          break;
        }
        case "label_deleted": {
          // Its items were already updated, one `item_updated` each.
          const labelId = stringField(data, "label_id");
          if (labelId !== undefined) this.deleteLabel(labelId);
          break;
        }
        case "item_created": {
          const item = eventCard();
          if (item !== undefined && !ours(item.kind)) this.mergeProject(item);
          else if (item !== undefined) {
            this.adjustTotal(item.status_id, 1);
            mergeReady(item);
          }
          break;
        }
        case "item_updated":
        case "owner_changed":
        case "subscribers_changed":
        // Carries the card when its `duplicate_of` changed (re-pointed, its canonical deleted): by version.
        case "relations_changed": {
          const item = eventCard();
          if (partialCounts && item !== undefined && ours(item.kind) && Array.isArray(data.dependency_recount_boards)) {
            if (!this.mayHold(item)) break;
            this.recountSeq.set(item.id, event.seq);
            if (this.recountSeq.size > this.mapLimit) this.overflow = true;
            if (this.cards.has(item.id) || this.floor.has(item.id)) readCard(item);
            break;
          }
          if (partialCounts && (event.kind === "relations_changed" || (Array.isArray(data.fields) && data.fields.includes("dependencies")))) reload = true;
          if (item !== undefined && !ours(item.kind)) this.mergeProject(item);
          else if (item !== undefined && !needsCounts(item) && event.kind === "item_updated" && isCategoryOnly(Array.isArray(data.fields) ? data.fields : [])) {
            this.applyCategory(item, event.seq, partialCounts);
          } else if (item !== undefined && event.kind === "item_updated" && item.status_category === undefined && !this.cards.has(item.id)) {
            // A card without a status category is incomplete: a card that is not held is read, not stored from this event.
            readCard(item);
          } else if (item !== undefined) mergeReady(item);
          break;
        }
        case "item_moved":
        case "item_claimed":
        case "item_released": {
          const item = eventCard();
          const fromStatus = stringField(data, "from_status");
          if (partialCounts && item?.kind === "task" && fromStatus !== undefined
            && (this.status(fromStatus)?.category === "done") !== (this.status(item.status_id)?.category === "done")) reload = true;
          if (item !== undefined && !ours(item.kind)) this.mergeProject(item);
          else if (item !== undefined) {
            if (fromStatus !== undefined && fromStatus !== item.status_id) {
              this.adjustTotal(fromStatus, -1);
              this.adjustTotal(item.status_id, 1);
            }
            mergeReady(item);
            if (fromStatus !== undefined) this.resolveMoveFromEvent(item.id, item.status_id, fromStatus, event.seq);
          }
          break;
        }
        case "item_deleted": {
          const itemId = stringField(data, "item_id");
          const statusId = stringField(data, "status_id");
          const kind = data.kind ?? (itemId === undefined ? undefined : kindOfId(itemId));
          if (!ours(kind)) {
            if (itemId !== undefined && kind === "project") this.deleteProject(itemId);
            break;
          }
          if (statusId !== undefined) this.adjustTotal(statusId, -1);
          if (itemId !== undefined) this.deleteItem(itemId);
          break;
        }
        case "item_board_changed": {
          // A task moved to another board (phase 17). This board's feed has
          // one of the move's two rows: the departure (the card leaves) or
          // the arrival (it comes in, at the bottom of its new column, like
          // a new task). Both carry the card after the move.
          const item = readItem(data.item);
          if (item === undefined || !ours(item.kind)) break;
          const own = this.currentBoard?.id;
          const departure = data.departure === true || (own !== undefined && item.board_id !== own);
          if (departure) this.departItem(item.id, item.version, sourceStatus(data));
          else {
            // Counted once, in either order: totals move only with events
            // (a page never changes them), so a total read before this row
            // never counts the card, even when a page fetched after the move
            // holds it already; a total read after it comes with a cursor
            // past this row, which the seq rule above then skips.
            if (this.mayHold(item)) this.adjustTotal(item.status_id, 1);
            mergeReady(item);
          }
          break;
        }
        case "comment_added": {
          const comment = isRecord(data.comment) ? data.comment : undefined;
          const itemId = comment === undefined ? undefined : stringField(comment, "item_id");
          const count = numberField(data, "comment_count");
          if (itemId !== undefined && count !== undefined && ours(kindOfId(itemId))) this.applyCounter(itemId, "comment_count", count, event.seq);
          break;
        }
        case "attachment_added":
        case "attachment_removed": {
          // The card's `attachment_count` is a counter (no version bump): by seq.
          const item = isRecord(data.item) ? data.item : undefined;
          const itemId = item === undefined ? undefined : stringField(item, "id");
          const count = item === undefined ? undefined : numberField(item, "attachment_count");
          if (itemId !== undefined && count !== undefined && ours(kindOfId(itemId))) this.applyCounter(itemId, "attachment_count", count, event.seq);
          break;
        }
        case "owner_activity": {
          // Liveness without a version bump: by seq, and only for the card's current owner.
          const itemId = stringField(data, "item_id") ?? event.item;
          const owner = isRecord(data.owner) ? stringField(data.owner, "id") : undefined;
          const at = numberField(data, "at");
          if (itemId !== undefined && owner !== undefined && at !== undefined && ours(kindOfId(itemId))) this.applyActivity(itemId, owner, at, event.seq);
          break;
        }
        case "item_counters": {
          const itemId = stringField(data, "item_id");
          if (itemId === undefined || !ours(kindOfId(itemId))) break;
          for (const counter of COUNTERS) {
            const value = numberField(data, counter);
            if (value !== undefined) this.applyCounter(itemId, counter, value, event.seq);
          }
          break;
        }
        default:
          break;
      }

      this.expireOverlays();
    });
    return { rerank, reload: reload || this.overflow, refreshBoard };
  }

  /**
   * @internal Starts a next-page request. Automatic requests wait out the
   * column's backoff and stop once it has failed; a manual one resets both.
   */
  beginPage(status: StatusId, now: number, manual = false): PageRequest | undefined {
    const column = this.columns.get(status);
    if (column === undefined || column.loading || column.stale || column.next === undefined) return undefined;
    if (!manual && (column.failed || now < column.retryAt)) return undefined;
    this.batch(() => {
      column.loading = true;
      if (manual) {
        column.failures = 0;
        column.failed = false;
        column.retryAt = 0;
      }
      this.markColumn(status);
    });
    return { generation: column.generation, after: column.next };
  }

  /**
   * @internal Merges a page. The first page after `column_reranked` replaces
   * the column's stale order: the old ids leave the column and come back only
   * when a fresh page delivers them with their new ranks.
   */
  applyPage(status: StatusId, generation: number, page: Paged<ItemCard>): boolean {
    const column = this.columns.get(status);
    if (column === undefined || column.generation !== generation) return false;
    this.batch(() => {
      if (column.stale) {
        for (const id of column.ids) this.addUnplaced(id, status);
        column.ids = [];
        column.stale = false;
        column.bound = undefined;
      }
      // Every row of the page counts, whatever its status and whether or not the store keeps it.
      for (const card of page.items) {
        if (column.bound === undefined || compareCards(card, column.bound) > 0) column.bound = { rank: card.rank, id: card.id };
      }
      const sourceSeq = cursorSeq(page.cursor);
      // Re-ranking does not bump versions: an equal version replaces a stale rank.
      for (const card of page.items) this.mergeCard(card, sourceSeq, this.staleRank.has(card.id), false);
      column.next = page.next;
      column.loading = false;
      column.failures = 0;
      column.retryAt = 0;
      column.failed = false;
      this.placeInRange(status);
      this.markColumn(status);
    });
    return true;
  }

  /**
   * @internal Merges a card another query read after the store's last
   * `column_reranked` for its column could have reached it (the unified
   * view's server pages, which reload on a re-rank): strictly newer versions,
   * or an equal version for a card whose rank is stale, since re-ranking
   * bumps no version (the column page rule).
   */
  applyHeldCard(item: ItemCard, cursor: Cursor): void {
    this.batch(() => { this.mergeCard(cardOf(item), cursorSeq(cursor), this.staleRank.has(item.id)); });
  }

  /** @internal */
  applyFetchedItem(item: ItemCard, cursor: Cursor): void {
    // Strictly newer versions only: a fetch may have been read before a
    // re-rank, so an equal version cannot be trusted to carry a fresh rank.
    this.batch(() => { this.mergeCard(cardOf(item), cursorSeq(cursor)); });
  }

  /**
   * @internal Records a failed page or re-pull request. `retryAt` is when an
   * automatic retry may run; `undefined` gives up until a manual retry. A
   * stale column keeps its old contents and stays stale.
   */
  failPage(status: StatusId, generation: number, retryAt: number | undefined): void {
    const column = this.columns.get(status);
    if (column === undefined || column.generation !== generation) return;
    this.batch(() => {
      column.loading = false;
      column.failures += 1;
      column.retryAt = retryAt ?? 0;
      column.failed = retryAt === undefined;
      this.markColumn(status);
    });
  }

  /** @internal Starts (or retries) the re-pull of a stale column, if still current. */
  beginRerankPage(status: StatusId, generation: number): boolean {
    const column = this.columns.get(status);
    if (column === undefined || column.generation !== generation || !column.stale) return false;
    this.batch(() => {
      column.loading = true;
      this.markColumn(status);
    });
    return true;
  }

  /** @internal Re-notifies a column's readers, e.g. when its backoff has elapsed. */
  touchColumn(status: StatusId): void {
    if (!this.columns.has(status)) return;
    this.batch(() => this.markColumn(status));
  }

  /** @internal */
  setOutOfSync(value: boolean): void {
    if (this.currentOutOfSync === value) return;
    this.batch(() => {
      this.currentOutOfSync = value;
      this.changedBoard = true;
    });
  }

  /** @internal */
  setReloading(value: boolean): void {
    if (this.currentReloading !== value) this.batch(() => { this.currentReloading = value; this.changedBoard = true; });
  }

  /** @internal The board no longer exists (event or a not_found re-pull). */
  markBoardDeleted(): void {
    if (this.currentBoardDeleted) return;
    this.batch(() => {
      this.currentBoardDeleted = true;
      this.currentReloading = false;
      this.changedBoard = true;
    });
  }

  /** @internal A scoped read cannot establish access to the board. */
  markBoardUnavailable(): void {
    if (this.currentBoardUnavailable) return;
    this.batch(() => {
      this.clearBoardData();
      this.currentBoardUnavailable = true;
      this.currentBoard = null;
      this.currentCursor = null;
      this.instructionsTextVersion = 0;
      this.currentOutOfSync = false;
      this.currentReloading = false;
      this.currentMember = null;
      this.currentRole = null;
      this.membershipCarried = false;
      this.currentMembershipFailed = false;
    });
  }

  /** @internal */
  takeReloadRequest(): boolean {
    const result = this.overflow;
    this.overflow = false;
    return result;
  }

  /** @internal The cards an incomplete event named, to be read once. */
  takeIncomplete(): ItemId[] {
    const ids = [...this.incomplete];
    this.incomplete.clear();
    return ids;
  }

  /**
   * @internal Shows `priority` on a held card at once (the quick picker).
   * Until `settlePriority` with the returned token, every newer card that
   * arrives keeps showing it; a later set of the same card takes over.
   */
  beginPriority(id: ItemId, priority: Priority): symbol | undefined {
    const held = this.cards.get(id);
    if (held === undefined || this.tombstones.has(id)) return undefined;
    const token = Symbol(id);
    this.priorityShown.set(id, { token, priority, base: this.priorityShown.get(id)?.base ?? held.priority });
    this.batch(() => {
      this.cards.set(id, { ...held, priority });
      this.changedCards.add(id);
    });
    return token;
  }

  /**
   * @internal Ends a priority set: unless a later set took over, the card
   * shows the newest priority the server is known to hold again (a refusal
   * rolls back), then the write's answer, if any, merges by version.
   */
  settlePriority(id: ItemId, token: symbol, answer?: { card: ItemCard; seq: number }): void {
    this.batch(() => {
      const shown = this.priorityShown.get(id);
      const held = this.cards.get(id);
      if (shown?.token === token) {
        this.priorityShown.delete(id);
        if (held !== undefined && held.priority !== shown.base) {
          this.cards.set(id, { ...held, priority: shown.base });
          this.changedCards.add(id);
        }
      }
      if (answer !== undefined) this.mergeCard(cardOf(answer.card), answer.seq);
    });
  }

  /** @internal */
  beginOptimisticMove(taskId: ItemId, targetStatus: StatusId, position: Position): MoveTicket | undefined {
    const original = this.cards.get(taskId);
    const target = this.columns.get(targetStatus);
    if (original === undefined || target === undefined || this.pendingByTask.has(taskId) || this.tombstones.has(taskId)) return undefined;
    const sourceStatus = original.status_id;
    const source = this.columns.get(sourceStatus);
    // A provisional rank between stale neighbours would mean nothing after the re-pull.
    if (target.stale || source?.stale === true || this.staleRank.has(taskId)) return undefined;
    const sourceIndex = source === undefined ? -1 : this.indexIn(source, taskId, original);
    const wasPlaced = sourceIndex >= 0;
    const [left, right] = this.moveNeighbours(target, taskId, position);
    const rank = provisionalRank(left?.rank, right?.rank);
    const token = Symbol(taskId);
    const ticket: MoveTicket = {
      token,
      task: taskId,
      original,
      sourceIndex,
      wasPlaced,
      sourceStatus,
      targetStatus,
      sourceGeneration: source?.generation ?? -1,
      targetGeneration: target.generation,
      targetIndex: -1,
    };

    this.batch(() => {
      if (wasPlaced && source !== undefined) {
        source.ids.splice(sourceIndex, 1);
        this.markColumn(sourceStatus);
      }
      this.removeUnplaced(taskId);
      const optimistic = withCategory({ ...original, status_id: targetStatus, rank }, this.statusById.get(targetStatus)?.category);
      this.cards.set(taskId, optimistic);
      // The drop is placed by the range of the receiving column, as every stored card is: above the range it is held until a page covers it.
      this.placeCard(optimistic);
      ticket.targetIndex = this.indexIn(target, taskId, optimistic);
      this.pendingByTask.set(taskId, token);
      this.provisional.set(taskId, token);
      const overlay: MoveOverlay = { task: taskId, sourceStatus, targetStatus, resultSeq: undefined };
      this.overlays.set(token, overlay);
      if (sourceStatus !== targetStatus) {
        this.changeOverlayTotal(sourceStatus, -1);
        this.changeOverlayTotal(targetStatus, 1);
      }
      this.changedCards.add(taskId);
    });
    return ticket;
  }

  /** @internal */
  /**
   * Whether a response to this move may still place its card: only if both
   * columns still have the generations they had when the move began. Every
   * re-rank, column refresh and snapshot (the board epoch) gives a column a
   * new generation from a counter that never restarts, so a response that
   * crossed any of them can no longer be ordered against the columns' ranks.
   */
  canPlace(ticket: MoveTicket): boolean {
    const source = this.columns.get(ticket.sourceStatus);
    const target = this.columns.get(ticket.targetStatus);
    return (
      source !== undefined &&
      target !== undefined &&
      source.generation === ticket.sourceGeneration &&
      target.generation === ticket.targetGeneration
    );
  }

  /**
   * Marks for the conflict re-pull: it changes whenever any column is
   * re-ranked, refreshed or rebuilt, so a fetch that crossed one is not used.
   */
  get generationMark(): number {
    return this.generations;
  }

  /** @internal Each column's generation: it changes when that column is re-ranked, refreshed or rebuilt. */
  columnGenerations(): ReadonlyMap<StatusId, number> {
    return new Map([...this.columns].map(([status, column]) => [status, column.generation]));
  }

  /** @internal One column's generation, or undefined when the board has no such column. */
  columnGeneration(status: StatusId): number | undefined {
    return this.columns.get(status)?.generation;
  }

  /**
   * @internal Settles a successful move at once: the card stops being pending
   * (and can be dragged again) whatever the response cursor says, which may be
   * ahead of this board's events only because another board wrote. The
   * totals overlay of a real move (a new version) waits for the move's own
   * `item_moved` event, which this board's stream always delivers; a no-op
   * (the version the move was sent with) emits no event, so its overlay goes.
   *
   * Placement follows one rule: the response places the card only if
   * `canPlace` holds. Otherwise newer events and the columns' fresh pages
   * decide; the response's card is applied only if strictly newer than the
   * held one, and if the card's position is unknown it stays visible, marked
   * stale, while both columns refresh (returned for the caller to re-pull).
   */
  completeOptimisticMove(ticket: MoveTicket, task: ItemCard, resultSeq: number): Rollback {
    let settled: Rollback = { outcome: "none", refresh: [] };
    this.batch(() => {
      const overlay = this.overlays.get(ticket.token);
      const current = this.cards.get(ticket.task);
      const noop = task.version === ticket.original.version;
      // Still shown where the move put it: nothing newer has decided its place.
      const provisional = current !== undefined && this.provisional.get(ticket.task) === ticket.token;
      if (this.pendingByTask.get(ticket.task) === ticket.token) {
        this.pendingByTask.delete(ticket.task);
        this.changedCards.add(ticket.task);
      }
      if (overlay !== undefined) {
        if (noop || this.currentLastSeq >= resultSeq) {
          this.removeOverlay(ticket.token);
        } else {
          overlay.resultSeq = resultSeq;
          this.queueOverlay(ticket.token, resultSeq);
        }
      }
      if (this.canPlace(ticket)) {
        // Equal version: the server's rank replaces the provisional one.
        this.mergeCard(task, resultSeq, provisional);
        this.releaseProvisional(ticket.task, ticket.token);
        return;
      }
      if (current === undefined || this.tombstones.has(ticket.task)) return;
      // A page or event already decided its place: only a strictly newer
      // response could add anything, and then only its content.
      if (!provisional && task.version <= current.version) return;
      this.releaseProvisional(ticket.task, ticket.token);
      const previous = this.placementOf(ticket.task, current);
      if (task.version > current.version) {
        // Strictly newer: take its content and version, never its placement.
        this.mergeCard(task, resultSeq, false, false);
        const index =
          previous.status === task.status_id && previous.index >= 0
            ? previous.index
            : task.status_id === ticket.targetStatus
              ? ticket.targetIndex
              : undefined;
        settled = { outcome: "refresh", refresh: this.parkWhileRefreshing(ticket, index) };
      } else {
        // A no-op seen through changed columns: the card is where it was before the move.
        this.cards.set(ticket.task, withCategory({ ...current, status_id: ticket.original.status_id, rank: ticket.original.rank }, ticket.original.status_category));
        settled = { outcome: "refresh", refresh: this.parkWhileRefreshing(ticket, ticket.wasPlaced ? ticket.sourceIndex : undefined) };
      }
    });
    return settled;
  }

  /** @internal */
  /**
   * Rolls back a failed optimistic move. If neither column's generation
   * changed while the move was in flight, the card goes back to its original
   * place. Otherwise its saved rank cannot be compared with the columns' ranks
   * any more: the card returns to its pre-move index in its source column, and
   * both columns go into the refresh state (old contents shown, marked stale,
   * re-pulled from their first page by the caller). A newer version that
   * arrived meanwhile always wins and nothing is restored.
   */
  failOptimisticMove(ticket: MoveTicket): Rollback {
    if (this.pendingByTask.get(ticket.task) !== ticket.token) return { outcome: "none", refresh: [] };
    let rollback: Rollback = { outcome: "none", refresh: [] };
    this.batch(() => {
      this.removeOverlay(ticket.token);
      this.pendingByTask.delete(ticket.task);
      this.changedCards.add(ticket.task);
      const current = this.cards.get(ticket.task);
      // A page, event or response replaced the provisional card: it decides.
      const provisional = this.provisional.get(ticket.task) === ticket.token;
      this.releaseProvisional(ticket.task, ticket.token);
      if (current === undefined || !provisional || this.tombstones.has(ticket.task)) return;
      const restored = withCategory({ ...current, status_id: ticket.original.status_id, rank: ticket.original.rank }, ticket.original.status_category);
      if (this.canPlace(ticket)) {
        const previous = this.placementOf(ticket.task, current);
        this.unplaceAt(previous);
        this.cards.set(ticket.task, restored);
        if (ticket.wasPlaced) this.insertCard(ticket.sourceStatus, restored);
        else this.addUnplaced(ticket.task, ticket.sourceStatus);
        rollback = { outcome: "restored", refresh: [] };
        return;
      }
      // Back at its pre-move index, stale like the rest of the column, so it
      // stays visible until the fresh first page replaces the order.
      this.cards.set(ticket.task, restored);
      rollback = { outcome: "refresh", refresh: this.parkWhileRefreshing(ticket, ticket.wasPlaced ? ticket.sourceIndex : undefined) };
    });
    return rollback;
  }

  /** Where `task` is shown now (its column and index), or index -1 when not placed. */
  private placementOf(task: ItemId, card: ItemCard): { status: StatusId; index: number } {
    const column = this.columns.get(card.status_id);
    return { status: card.status_id, index: column === undefined ? -1 : this.indexIn(column, task, card) };
  }

  private unplaceAt(placement: { status: StatusId; index: number }): void {
    const column = this.columns.get(placement.status);
    if (column === undefined || placement.index < 0) return;
    column.ids.splice(placement.index, 1);
    this.markColumn(placement.status);
  }

  /**
   * The card's position can no longer be trusted (a column changed under its
   * move): take it off the columns, put the move's source and target columns
   * into the refresh state, and show the held card in its column at `index`
   * (its last known place), marked stale like the rest, so it never vanishes
   * while the fresh first pages decide the order. Returns the refreshes.
   */
  private parkWhileRefreshing(ticket: MoveTicket, index: number | undefined): Array<RerankRequest & { status: StatusId }> {
    // The card can only be shown in the move's columns or its held card's column.
    for (const status of new Set([ticket.sourceStatus, ticket.targetStatus, this.cards.get(ticket.task)?.status_id])) {
      const column = status === undefined ? undefined : this.columns.get(status);
      const at = column === undefined ? -1 : column.ids.indexOf(ticket.task);
      if (column !== undefined && status !== undefined && at >= 0) {
        column.ids.splice(at, 1);
        this.markColumn(status);
      }
    }
    this.removeUnplaced(ticket.task);
    const refresh: Array<RerankRequest & { status: StatusId }> = [];
    for (const status of new Set([ticket.sourceStatus, ticket.targetStatus])) {
      const column = this.columns.get(status);
      if (column !== undefined) refresh.push(this.invalidateColumn(status, column));
    }
    const card = this.cards.get(ticket.task);
    this.staleRank.add(ticket.task);
    this.changedCards.add(ticket.task);
    const home = card === undefined ? undefined : this.columns.get(card.status_id);
    if (card === undefined || home === undefined) return refresh;
    if (index === undefined || index < 0 || !home.stale) {
      this.addUnplaced(ticket.task, card.status_id);
    } else {
      home.ids.splice(Math.min(Math.max(index, 0), home.ids.length), 0, ticket.task);
      this.markColumn(card.status_id);
    }
    return refresh;
  }

  /**
   * Puts a column into the refresh state: every rank held for it is treated as
   * meaningless, the old order stays on screen (marked stale, so no comparison
   * mixes its ranks with fresh ones), in-flight pages are dropped, and the
   * caller re-pulls it from its first page under the returned generation.
   */
  private invalidateColumn(status: StatusId, column: ColumnState): RerankRequest & { status: StatusId } {
    for (const taskId of column.ids) this.staleRank.add(taskId);
    for (const taskId of this.unplacedByStatus.get(status) ?? []) this.staleRank.add(taskId);
    column.loading = true;
    column.generation = this.nextGeneration();
    column.stale = true;
    column.failures = 0;
    column.retryAt = 0;
    column.failed = false;
    this.markColumn(status);
    return { status, generation: column.generation };
  }

  private nextGeneration(): number {
    this.generations += 1;
    return this.generations;
  }

  private batch<T>(fn: () => T): T {
    this.batchDepth += 1;
    try {
      return fn();
    } finally {
      this.batchDepth -= 1;
      if (this.batchDepth === 0) this.flush();
    }
  }

  private flush(): void {
    if (!this.forceNotify && !this.changedBoard && !this.changedLabels && !this.changedProjects && this.changedColumns.size === 0 && this.changedCards.size === 0) return;
    const change: StoreChange = {
      board: this.changedBoard,
      labels: this.changedLabels,
      projects: this.changedProjects,
      columns: new Set(this.changedColumns),
      cards: new Set(this.changedCards),
    };
    this.changedBoard = false;
    this.changedLabels = false;
    this.changedProjects = false;
    this.changedColumns.clear();
    this.changedCards.clear();
    this.forceNotify = false;
    for (const listener of this.listeners) {
      try {
        listener(change);
      } catch (error) {
        // A view subscriber cannot interrupt state application, but its
        // failure must stay visible (console, page errors in the e2e).
        queueMicrotask(() => {
          throw error;
        });
      }
    }
  }

  private markColumn(id: StatusId): void { this.changedColumns.add(id); }

  private adjustTotal(status: StatusId, amount: number): void {
    const column = this.columns.get(status);
    if (column === undefined) return;
    column.total += amount;
    this.markColumn(status);
  }

  private deleteItem(id: ItemId): void {
    this.dropItem(id);
    this.tombstones.add(id);
  }

  /**
   * A departure (`item_board_changed` on the source board): the card leaves
   * this view and its column's total, and no card at `version` or older
   * comes back (a page or answer read before the move). `fromStatus` is the
   * column it left, for a card not held (not paged in yet).
   */
  private departItem(id: ItemId, version: number, fromStatus: StatusId | undefined): void {
    const gone = this.departed.get(id);
    if ((gone !== undefined && gone >= version) || this.tombstones.has(id)) return;
    // The status it left, as the daemon had it (a held card may sit at an
    // optimistic move's provisional column, whose total does not count it).
    const status = fromStatus ?? this.unplacedById.get(id) ?? this.cards.get(id)?.status_id;
    if (status !== undefined) this.adjustTotal(status, -1);
    this.dropItem(id);
    this.departed.set(id, version);
    if (this.departed.size > this.mapLimit) this.overflow = true;
  }

  /** Whether a card at this version may be held: not deleted, and newer than its departure. */
  private mayHold(card: { id: ItemId; version: number }): boolean {
    if (this.tombstones.has(card.id)) return false;
    const gone = this.departed.get(card.id);
    return gone === undefined || card.version > gone;
  }

  /** Takes a card off the view and forgets its bookkeeping (a delete, a departure). */
  private dropItem(id: ItemId): void {
    const old = this.cards.get(id);
    if (old !== undefined) {
      const column = this.columns.get(old.status_id);
      const index = column === undefined ? -1 : this.indexIn(column, id, old);
      if (column !== undefined && index >= 0) {
        column.ids.splice(index, 1);
        this.markColumn(old.status_id);
      }
      this.cards.delete(id);
      this.cardCounterSeq.delete(id);
      this.changedCards.add(id);
    }
    this.floor.delete(id);
    this.recountSeq.delete(id);
    this.activitySeq.delete(id);
    this.pendingActivity.delete(id);
    this.removeUnplaced(id);
    this.staleRank.delete(id);
    this.provisional.delete(id);
    this.priorityShown.delete(id);
    const token = this.pendingByTask.get(id);
    if (token !== undefined) {
      this.removeOverlay(token);
      this.pendingByTask.delete(id);
    }
  }

  /**
   * An `item_updated` naming only `status_category` (its status was
   * reclassified): the daemon does not bump the version, so at an equal
   * version only the projected category is taken, never the placement or
   * anything else (the re-rank precedent: equal versions replace). A held
   * card shown elsewhere (an optimistic move) keeps its own; a newer
   * version merges as usual.
   */
  private applyCategory(card: ItemCard, sourceSeq: number, partialCounts: boolean): void {
    const held = this.cards.get(card.id);
    if (held === undefined || card.version !== held.version) {
      this.mergeCard(card, sourceSeq, false, true, partialCounts);
      return;
    }
    if (this.tombstones.has(card.id) || this.provisional.has(card.id) || held.status_id !== card.status_id) return;
    if (held.status_category === card.status_category) return;
    const next: ItemCard = { ...held };
    if (card.status_category === undefined) delete next.status_category;
    else next.status_category = card.status_category;
    this.cards.set(card.id, next);
    this.changedCards.add(card.id);
  }

  private mergeCard(card: ItemCard, sourceSeq: number, allowEqual = false, place = true, partialCounts = false): boolean {
    // Deleted, moved away (and not back since), or on another board now
    // (an answer read through an old number's alias).
    if (!this.mayHold(card)) return false;
    if (this.currentBoard !== null && card.board_id !== undefined && card.board_id !== this.currentBoard.id) return false;
    if (this.lightInit && card.status_category !== undefined) {
      const boardId = card.board_id ?? this.currentBoard?.id;
      if (boardId !== undefined) this.ensureLightStatus(card.status_id, card.status_category, boardId);
    }
    this.departed.delete(card.id);
    const previous = this.cards.get(card.id);
    if (!partialCounts && this.recountSeq.has(card.id)) {
      if (sourceSeq < (this.recountSeq.get(card.id) ?? 0)) {
        if (previous === undefined) this.incomplete.add(card.id);
        return false;
      }
      this.recountSeq.delete(card.id);
    }
    if (previous === undefined) {
      const seen = this.floor.get(card.id);
      if (seen !== undefined) {
        if (card.version < seen) return false;
        this.floor.delete(card.id);
      }
    }
    if (previous !== undefined && (allowEqual ? card.version < previous.version : card.version <= previous.version)) {
      this.mergeIncomingCounters(previous, card, sourceSeq, partialCounts);
      return false;
    }
    const previousSeq = this.cardCounterSeq.get(card.id);
    const patched = this.patchFromCounterMap(card, sourceSeq, previous === undefined ? undefined : { card: previous, seq: previousSeq }, partialCounts);
    this.reconcileActivity(patched, sourceSeq, previous);
    const shown = this.priorityShown.get(card.id);
    if (shown !== undefined) {
      shown.base = patched.priority;
      patched.priority = shown.priority;
    }
    const placementChanged = previous === undefined || previous.status_id !== patched.status_id || previous.rank !== patched.rank;
    if (previous !== undefined) {
      if (placementChanged) {
        const oldColumn = this.columns.get(previous.status_id);
        const oldIndex = oldColumn === undefined ? -1 : this.indexIn(oldColumn, card.id, previous);
        if (oldColumn !== undefined && oldIndex >= 0) {
          oldColumn.ids.splice(oldIndex, 1);
          this.markColumn(previous.status_id);
        }
        this.removeUnplaced(card.id);
      }
    }
    this.cards.set(card.id, patched);
    this.staleRank.delete(card.id);
    this.provisional.delete(card.id);
    this.cardCounterSeq.set(card.id, this.freshestCounterSeqs(card, sourceSeq, previousSeq, partialCounts));
    if (placementChanged) {
      if (place) this.placeCard(patched);
      else this.addUnplaced(card.id, patched.status_id);
    }
    this.changedCards.add(card.id);
    return true;
  }

  private patchFromCounterMap(card: ItemCard, sourceSeq: number, previous?: { card: ItemCard; seq: CardCounterSeq | undefined }, partialCounts = false): ItemCard {
    const entry = this.counters.get(card.id);
    const previousSeq = previous?.seq;
    const patched: ItemCard = { ...card };
    for (const counter of COUNTERS) {
      let value = card[counter];
      const omitted = partialCounts && dependencyCounter(counter) && value === undefined;
      const incomingSeq = omitted ? -1 : sourceSeq;
      if (previous !== undefined && (omitted || (previousSeq?.[counter] ?? -1) > incomingSeq)) value = previous.card[counter];
      // The counter map's event is newer than both.
      const mapped = entry?.[counter];
      if (mapped !== undefined && mapped.seq > Math.max(incomingSeq, previousSeq?.[counter] ?? -1)) value = mapped.value;
      if (value !== undefined) patched[counter] = value;
      else if (dependencyCounter(counter)) delete patched[counter];
    }
    return patched;
  }

  private mergeIncomingCounters(previous: ItemCard, incoming: ItemCard, sourceSeq: number, partialCounts: boolean): void {
    const freshness = this.cardCounterSeq.get(previous.id);
    const patched = this.patchFromCounterMap(incoming, sourceSeq, { card: previous, seq: freshness }, partialCounts);
    this.cardCounterSeq.set(previous.id, this.freshestCounterSeqs(incoming, sourceSeq, freshness, partialCounts));
    // Not newer by version, but possibly newer by seq in `owner_active_at`
    // (a heartbeat or an owner's comment bumps no version).
    const activity = this.newerActivity(previous, incoming, sourceSeq);
    if (activity === undefined && COUNTERS.every((counter) => patched[counter] === previous[counter])) return;
    const next: ItemCard = { ...previous };
    for (const counter of COUNTERS) {
      const value = patched[counter];
      if (value !== undefined) next[counter] = value;
      else if (dependencyCounter(counter)) delete next[counter];
    }
    if (activity !== undefined) {
      next.owner_active_at = activity;
      this.activitySeq.set(previous.id, sourceSeq);
    }
    this.cards.set(previous.id, next);
    this.changedCards.add(previous.id);
  }

  /**
   * The incoming card's `owner_active_at` when it is newer by seq than the
   * held card's and is about the same owner; undefined otherwise.
   */
  private newerActivity(previous: ItemCard, incoming: ItemCard, sourceSeq: number): number | undefined {
    if (sourceSeq <= (this.activitySeq.get(previous.id) ?? -1)) return undefined;
    if (previous.owner === undefined || incoming.owner?.id !== previous.owner.id) return undefined;
    const at = incoming.owner_active_at;
    return at === undefined || at === previous.owner_active_at ? undefined : at;
  }

  /**
   * Settles `owner_active_at` on a card about to replace `previous` (strictly
   * newer by version, from `sourceSeq`): a held value from a later
   * `owner_activity` event about the same owner is newer than the source
   * and stays, and so does an event that arrived before the card did.
   * Updates the card's activity seq.
   */
  private reconcileActivity(card: ItemCard, sourceSeq: number, previous: ItemCard | undefined): void {
    let seq = sourceSeq;
    const held = this.activitySeq.get(card.id);
    if (previous !== undefined && held !== undefined && held > sourceSeq && card.owner !== undefined && previous.owner?.id === card.owner.id) {
      if (previous.owner_active_at !== undefined) card.owner_active_at = previous.owner_active_at;
      seq = held;
    }
    const pending = this.pendingActivity.get(card.id);
    if (pending !== undefined) {
      this.pendingActivity.delete(card.id);
      if (pending.seq > seq && card.owner?.id === pending.owner) {
        card.owner_active_at = pending.at;
        seq = pending.seq;
      }
    }
    this.activitySeq.set(card.id, seq);
  }

  /** An `owner_activity` event at `seq`: the card's owner showed activity at `at`. */
  private applyActivity(item: ItemId, owner: AgentId, at: number, seq: number): void {
    if (this.tombstones.has(item)) return;
    const card = this.cards.get(item);
    if (card === undefined) {
      // Not held yet (a later page): kept for when the card arrives.
      const pending = this.pendingActivity.get(item);
      if (pending === undefined || seq > pending.seq) this.pendingActivity.set(item, { owner, at, seq });
      if (this.pendingActivity.size > this.mapLimit) this.overflow = true;
      return;
    }
    if (seq <= (this.activitySeq.get(item) ?? -1) || card.owner?.id !== owner) return;
    this.activitySeq.set(item, seq);
    if (card.owner_active_at === at) return;
    this.cards.set(item, { ...card, owner_active_at: at });
    this.changedCards.add(item);
  }

  private freshestCounterSeqs(card: ItemCard, sourceSeq: number, previous: CardCounterSeq | undefined, partialCounts: boolean): CardCounterSeq {
    const entry = this.counters.get(card.id);
    const freshest = (counter: CounterName): number => {
      const omitted = partialCounts && dependencyCounter(counter) && card[counter] === undefined;
      return Math.max(omitted ? -1 : sourceSeq, previous?.[counter] ?? -1, entry?.[counter]?.seq ?? -1);
    };
    return {
      comment_count: freshest("comment_count"),
      child_count: freshest("child_count"),
      open_child_count: freshest("open_child_count"),
      task_count: freshest("task_count"),
      open_task_count: freshest("open_task_count"),
      attachment_count: freshest("attachment_count"),
      dep_count: freshest("dep_count"),
      open_deps: freshest("open_deps"),
    };
  }

  private applyCounter(item: ItemId, counter: CounterName, value: number, seq: number): void {
    const entry = this.counters.get(item) ?? {};
    const old = entry[counter];
    if (old === undefined || seq > old.seq) {
      entry[counter] = { value, seq };
      this.counters.set(item, entry);
      if (this.counters.size > this.mapLimit) this.overflow = true;
    }
    const card = this.cards.get(item);
    const freshness = this.cardCounterSeq.get(item);
    if (card === undefined || freshness === undefined || seq <= freshness[counter]) return;
    this.cards.set(item, { ...card, [counter]: value });
    this.cardCounterSeq.set(item, { ...freshness, [counter]: seq });
    this.changedCards.add(item);
  }

  private placeCard(card: ItemCard): void {
    const column = this.columns.get(card.status_id);
    if (column === undefined) return;
    if (column.stale) {
      // A fresh rank cannot be ordered against the stale ones on screen.
      this.addUnplaced(card.id, card.status_id);
      return;
    }
    if (column.next !== undefined && (column.bound === undefined || compareCards(card, column.bound) > 0)) {
      this.addUnplaced(card.id, card.status_id);
      return;
    }
    this.insertCard(card.status_id, card);
  }

  private insertCard(status: StatusId, card: ItemCard): void {
    const column = this.columns.get(status);
    if (column === undefined) return;
    const index = lowerBound(column.ids, card, this.cards);
    if (column.ids[index] === card.id) return;
    column.ids.splice(index, 0, card.id);
    this.removeUnplaced(card.id);
    this.markColumn(status);
  }

  /**
   * Position of `id` in a column. A refreshing (stale) column's order is not
   * guaranteed to be sorted by rank (a rolled-back card returns to its old
   * index), so it is searched linearly; that state is transient and rare.
   */
  private indexIn(column: ColumnState, id: ItemId, card: ItemCard): number {
    if (column.stale) return column.ids.indexOf(id);
    const index = lowerBound(column.ids, card, this.cards);
    return column.ids[index] === id ? index : -1;
  }

  private addUnplaced(id: ItemId, status: StatusId): void {
    this.removeUnplaced(id);
    const ids = this.unplacedByStatus.get(status) ?? new Set<ItemId>();
    ids.add(id);
    // The held set changed (`heldIds`), not the loaded range.
    this.markColumn(status);
    this.unplacedByStatus.set(status, ids);
    this.unplacedById.set(id, status);
    if (this.unplacedById.size > this.mapLimit) this.overflow = true;
  }

  private removeUnplaced(id: ItemId): void {
    const status = this.unplacedById.get(id);
    if (status === undefined) return;
    this.unplacedById.delete(id);
    this.markColumn(status);
    const ids = this.unplacedByStatus.get(status);
    ids?.delete(id);
    if (ids?.size === 0) this.unplacedByStatus.delete(status);
  }

  private placeInRange(status: StatusId): void {
    const column = this.columns.get(status);
    const unplaced = this.unplacedByStatus.get(status);
    if (column === undefined) return;
    if (column.next === undefined) {
      if (unplaced !== undefined) {
        for (const id of [...unplaced]) {
          if (this.staleRank.has(id)) continue;
          const card = this.cards.get(id);
          if (card !== undefined && card.status_id === status) this.insertCard(status, card);
          else this.removeUnplaced(id);
        }
      }
      return;
    }

    const boundary = column.bound;
    if (boundary === undefined) return;

    for (let index = 0; index < column.ids.length;) {
      const id = column.ids[index];
      const card = id === undefined ? undefined : this.cards.get(id);
      if (id !== undefined && card !== undefined && compareCards(card, boundary) > 0) {
        column.ids.splice(index, 1);
        this.addUnplaced(id, status);
        this.markColumn(status);
      } else {
        index += 1;
      }
    }
    const candidates = this.unplacedByStatus.get(status);
    if (candidates === undefined) return;
    for (const id of [...candidates]) {
      if (this.staleRank.has(id)) continue;
      const card = this.cards.get(id);
      if (card === undefined || card.status_id !== status) {
        this.removeUnplaced(id);
        continue;
      }
      if (compareCards(card, boundary) > 0) continue;
      this.insertCard(status, card);
    }
  }

  private moveNeighbours(column: ColumnState, task: ItemId, position: Position): [ItemCard | undefined, ItemCard | undefined] {
    const taskCard = this.cards.get(task);
    const at = (index: number): ItemCard | undefined => {
      const id = column.ids[index];
      return id === undefined || id === task ? undefined : this.cards.get(id);
    };
    const nextAvailable = (index: number, step: -1 | 1): ItemCard | undefined => {
      let cursor = index;
      while (cursor >= 0 && cursor < column.ids.length) {
        const candidate = at(cursor);
        if (candidate !== undefined) return candidate;
        cursor += step;
      }
      return undefined;
    };
    if (position === "top") return [undefined, nextAvailable(0, 1)];
    if (position === "bottom") return [nextAvailable(column.ids.length - 1, -1), undefined];
    const anchorId = "before" in position ? position.before : position.after;
    if (anchorId === task) return [nextAvailable(column.ids.length - 1, -1), undefined];
    const anchor = this.cards.get(anchorId);
    const anchorIndex = anchor === undefined ? -1 : this.indexIn(column, anchorId, anchor);
    if (anchorIndex < 0) return [nextAvailable(column.ids.length - 1, -1), undefined];
    if ("before" in position) return [nextAvailable(anchorIndex - 1, -1), anchor];
    return [anchor, nextAvailable(anchorIndex + 1, 1)];
  }

  /**
   * The stream delivered a status change for `task`: the overlay of the move
   * it confirms (same columns; the same seq once the response named it) is
   * now part of the base totals. Overlays exist only for moves in flight or
   * awaiting their event, a handful at most, so the scan is cheap.
   */
  private resolveMoveFromEvent(task: ItemId, target: StatusId, from: StatusId, seq: number): void {
    for (const [token, overlay] of this.overlays) {
      if (overlay.task !== task || overlay.targetStatus !== target || overlay.sourceStatus !== from) continue;
      if (overlay.resultSeq !== undefined && overlay.resultSeq !== seq) continue;
      this.removeOverlay(token);
      if (this.pendingByTask.get(task) === token) this.pendingByTask.delete(task);
      this.changedCards.add(task);
      return;
    }
  }

  private changeOverlayTotal(status: StatusId, amount: number): void {
    const next = (this.overlayTotals.get(status) ?? 0) + amount;
    if (next === 0) this.overlayTotals.delete(status);
    else this.overlayTotals.set(status, next);
    this.markColumn(status);
  }

  private removeOverlay(token: symbol): void {
    const overlay = this.overlays.get(token);
    if (overlay === undefined) return;
    this.overlays.delete(token);
    if (overlay.sourceStatus !== overlay.targetStatus) {
      this.changeOverlayTotal(overlay.sourceStatus, 1);
      this.changeOverlayTotal(overlay.targetStatus, -1);
    }
  }

  private queueOverlay(token: symbol, seq: number): void {
    const bucket = this.overlaysBySeq.get(seq);
    if (bucket !== undefined) {
      bucket.add(token);
      return;
    }
    this.overlaysBySeq.set(seq, new Set([token]));
    let low = 0;
    let high = this.overlaySeqs.length;
    while (low < high) {
      const middle = low + Math.floor((high - low) / 2);
      if ((this.overlaySeqs[middle] ?? Number.POSITIVE_INFINITY) < seq) low = middle + 1;
      else high = middle;
    }
    this.overlaySeqs.splice(low, 0, seq);
  }

  private expireOverlays(): void {
    while (this.overlaySeqs[0] !== undefined && this.overlaySeqs[0] <= this.currentLastSeq) {
      const seq = this.overlaySeqs.shift();
      if (seq === undefined) break;
      const tokens = this.overlaysBySeq.get(seq);
      this.overlaysBySeq.delete(seq);
      if (tokens === undefined) continue;
      for (const token of tokens) {
        const overlay = this.overlays.get(token);
        if (overlay === undefined || overlay.resultSeq !== seq) continue;
        this.removeOverlay(token);
        if (this.pendingByTask.get(overlay.task) === token) this.pendingByTask.delete(overlay.task);
        this.changedCards.add(overlay.task);
      }
    }
  }
}
