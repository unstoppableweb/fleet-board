import {
  cursorStoreId,
  cursorSeq,
  type AgentRef,
  type BoardSummary,
  type Cursor,
  type AgentId,
  type CreateItemParams,
  type EventEnvelope,
  type ItemCard,
  type ItemId,
  type ItemKind,
  type ItemWritten,
  type Label,
  type MethodName,
  type PageToken,
  type ParamsOf,
  type Position,
  type Priority,
  type ResultOf,
  type Rpc,
  type StatusId,
} from "../api/types";
import { BoardStore, type MoveTicket } from "./board";

export interface ControllerOptions {
  perStatus?: number;
  pageSize?: number;
  mapLimit?: number;
  /** The item kind the view shows (default: tasks). */
  kind?: ItemKind;
  /** The signed-in agent, whose membership the view shows. */
  self?: AgentId | null;
  /** The daemon announces `board.roles`: follow the agent's role on the board. */
  roles?: boolean;
  /** Task view: also keep the board's projects, for the project filter. */
  projectList?: boolean;
  /** Hosted board reads use the same not_found for a missing board and a missing grant. */
  onUnavailable?: () => void;
  /** Clock and timers, injectable for tests. */
  now?: () => number;
  setTimer?: (fn: () => void, ms: number) => unknown;
  clearTimer?: (handle: unknown) => void;
}

/** Automatic retries of a failed next-page request before the column shows an error. */
export const PAGE_RETRIES = 4;
const PAGE_BACKOFF_MS = 500;
const REPULL_BACKOFF_MS = 1_000;
const SNAPSHOT_BACKOFF_MS = 1_000;
/** Events kept while a snapshot is pending; the view reopens its stream from the snapshot anyway. */
const MAX_BUFFERED_EVENTS = 10_000;
/** Errors that a retry cannot fix. */
const PERMANENT = new Set(["not_found", "unauthorized", "invalid_request", "unsupported"]);
const MAX_BACKOFF_MS = 30_000;

function backoff(base: number, failures: number): number {
  return Math.min(MAX_BACKOFF_MS, base * 2 ** Math.max(0, failures - 1));
}

export type MoveResult =
  | { ok: true }
  | {
      ok: false;
      conflict: boolean;
      /** The agent is not a member of the board (`conflict/not_a_member`): it must join first. */
      notMember: boolean;
      /**
       * The board's move policy refused it (`conflict/owner_only`): only the
       * item's owner (`owner`, null when unowned) or a board admin may move it.
       */
      ownerOnly?: { owner: AgentRef | null };
      error: unknown;
    };

export type InstructionsSave =
  | { ok: true; version: number }
  /** The board's instructions moved past the editor's base: `version` and `text` are the newer ones. */
  | { ok: false; version: number; text: string };

/** Pages of `list_members` or of the board's projects read before giving up (500 each). */
const MAX_SIDE_PAGES = 10;
const SIDE_PAGE = 500;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function hasCode(error: unknown, code: string): boolean {
  return isRecord(error) && typeof error.code === "string" && error.code === code;
}

function isNotMember(error: unknown): boolean {
  return hasCode(error, "conflict") && isRecord(error) && isRecord(error.details) && error.details.reason === "not_a_member";
}

function conflictReason(error: unknown): unknown {
  return hasCode(error, "conflict") && isRecord(error) && isRecord(error.details) ? error.details.reason : undefined;
}

/** The owner a `conflict/owner_only` refusal names (null when unowned), or undefined for any other error. */
export function ownerOnlyOwner(error: unknown): AgentRef | null | undefined {
  if (conflictReason(error) !== "owner_only" || !isRecord(error) || !isRecord(error.details)) return undefined;
  const owner = error.details.owner;
  return isRecord(owner) && typeof owner.id === "string" && typeof owner.name === "string" ? { id: owner.id, name: owner.name } : null;
}

/** A `forbidden` answer because only a board admin may do it. */
export function isAdminRequired(error: unknown): boolean {
  return hasCode(error, "forbidden") && isRecord(error) && isRecord(error.details) && error.details.reason === "admin_required";
}

/** What the create form sends: `create_item` without the board and kind, which the view supplies. */
export type CreateDraft = Omit<CreateItemParams, "board" | "kind">;

export type CreateResult =
  | { ok: true; item: ItemCard; written: ItemWritten }
  | { ok: false; notMember: boolean; error: unknown };

function failed(error: unknown): MoveResult {
  const owner = ownerOnlyOwner(error);
  return {
    ok: false,
    conflict: hasCode(error, "conflict"),
    notMember: isNotMember(error),
    ...(owner !== undefined ? { ownerOnly: { owner } } : {}),
    error,
  };
}

function isPermanent(error: unknown): boolean {
  return isRecord(error) && typeof error.code === "string" && PERMANENT.has(error.code);
}

function ignoredMoveError(message: string): Error {
  return new Error(message);
}

export class BoardController {
  readonly store: BoardStore;
  private readonly perStatus: number;
  private readonly pageSize: number;
  /**
   * How requests name the board: the route's slug until the first snapshot,
   * then its immutable `brd_…` id, so a rename never breaks paging or re-pulls.
   */
  private board: string;
  readonly kind: ItemKind;
  private readonly projectList: boolean;
  private readonly onUnavailable: (() => void) | undefined;
  private readonly now: () => number;
  private readonly setTimer: (fn: () => void, ms: number) => unknown;
  private readonly clearTimer: (handle: unknown) => void;
  /** Bumped by every load and by `dispose`; a result from an older epoch is dropped. */
  private epoch = 0;
  private disposed = false;
  /** Aborts every in-flight request on `dispose`. */
  private readonly abort = new AbortController();
  private readonly timers = new Set<unknown>();
  private readonly sleepers = new Set<(awake: boolean) => void>();
  private readonly resources = new Set<{ close(): void }>();
  private snapshotLoading = false;
  private lightStatusesReq: Promise<void> | null = null;
  private lightLabelsReq: Promise<void> | null = null;
  /** A reset is pending: the next snapshot may start another timeline. */
  private rewound: boolean | "unavailable" = false;
  private bufferedEvents: EventEnvelope[] = [];
  private readonly reloadListeners = new Set<(cursor: Cursor) => void>();
  private readonly moveListeners = new Set<(written: ItemWritten) => void>();

  constructor(private readonly rpc: Rpc, board: string, options: ControllerOptions = {}) {
    this.board = board;
    this.kind = options.kind ?? "task";
    this.projectList = (options.projectList ?? false) && this.kind === "task";
    this.onUnavailable = options.onUnavailable;
    this.perStatus = options.perStatus ?? 50;
    this.pageSize = options.pageSize ?? 100;
    this.store = new BoardStore(options.mapLimit ?? 50_000, this.kind, options.self ?? null, options.roles ?? false);
    this.now = options.now ?? Date.now;
    this.setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.clearTimer = options.clearTimer ?? ((handle) => clearTimeout(handle as ReturnType<typeof setTimeout>));
  }

  get isDisposed(): boolean {
    return this.disposed;
  }

  /**
   * Ends this controller for good: aborts in-flight requests, cancels every
   * timer (page backoff, re-pull and snapshot retries), closes tracked
   * resources (the view's event stream) and ignores any late result. The
   * store keeps its last state for display. Called on unmount, on board
   * deletion and when the session's token changes.
   */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.epoch += 1;
    this.snapshotLoading = false;
    this.bufferedEvents = [];
    this.abort.abort();
    for (const handle of this.timers) this.clearTimer(handle);
    this.timers.clear();
    for (const wake of this.sleepers) wake(false);
    this.sleepers.clear();
    for (const resource of this.resources) {
      try { resource.close(); } catch { /* Closing is best effort. */ }
    }
    this.resources.clear();
    this.reloadListeners.clear();
    this.moveListeners.clear();
  }

  /** Hides a board and invalidates in-flight reads until its next snapshot. */
  suspendGrant(): void {
    if (this.disposed || this.store.boardDeleted) return;
    this.epoch += 1;
    this.snapshotLoading = false;
    this.bufferedEvents = [];
    this.rewound = "unavailable";
    if (this.store.boardUnavailable) return this.store.setReloading(false);
    this.store.markBoardUnavailable();
    this.onUnavailable?.();
  }

  /** Closes `resource` on `dispose` (at once if already disposed). */
  track(resource: { close(): void }): () => void {
    if (this.disposed) {
      resource.close();
      return () => undefined;
    }
    this.resources.add(resource);
    return () => this.resources.delete(resource);
  }

  /** The board reference requests use (`brd_…` once a snapshot has loaded). */
  get boardRef(): string {
    return this.board;
  }

  load(): Promise<void> {
    return this.startLoad();
  }

  /**
   * Reloads after a stream reset or `snapshot_required`: the snapshot may
   * start another timeline of the same store (a backup restore rewinds
   * seqs), so the store counts a new one (`BoardStore.timeline`).
   */
  reset(): Promise<void> {
    this.rewound ||= true;
    return this.startLoad();
  }

  applyEvent(event: EventEnvelope): void {
    if (this.disposed || this.store.boardDeleted || this.store.boardUnavailable) return;
    if (event.kind === "reset") {
      void this.reset().catch(() => undefined);
      return;
    }
    if (this.isOtherBoard(event)) return;
    if (this.snapshotLoading) {
      if (this.bufferedEvents.length < MAX_BUFFERED_EVENTS) this.bufferedEvents.push(event);
      return;
    }
    if (this.store.storeId === null || cursorStoreId(event.cursor) !== this.store.storeId) {
      void this.startLoad([event]).catch(() => undefined);
      return;
    }
    this.applyReadyEvent(event);
  }

  /**
   * Requests the column's next page. A failure backs off exponentially
   * (re-notifying the column when a retry is due) and, after `PAGE_RETRIES`,
   * leaves the column in an error state until `manual` is passed.
   */
  async loadMore(status: StatusId, manual = false): Promise<void> {
    // During a load the columns are about to be rebuilt: the view asks again
    // once the snapshot lands.
    if (this.disposed || this.store.boardDeleted || this.store.boardUnavailable || this.snapshotLoading) return;
    const epoch = this.epoch;
    const request = this.store.beginPage(status, this.now(), manual);
    if (request === undefined) return;
    try {
      const page = await this.call("list_items", {
        board: this.board,
        kind: this.kind,
        status,
        limit: this.pageSize,
        after: request.after,
      });
      if (epoch !== this.epoch) return;
      if (!this.acceptCursor(page.cursor, epoch)) return;
      if (this.store.applyPage(status, request.generation, page)) {
        this.reloadOnOverflow();
        this.repullIncomplete(epoch, true);
      }
    } catch (error) {
      if (epoch !== this.epoch) return;
      if (hasCode(error, "snapshot_required")) {
        this.store.failPage(status, request.generation, this.now());
        await this.resetQuietly();
        return;
      }
      const failures = this.store.failures(status) + 1;
      if (failures > PAGE_RETRIES) {
        this.store.failPage(status, request.generation, undefined);
        return;
      }
      const delay = backoff(PAGE_BACKOFF_MS, failures);
      this.store.failPage(status, request.generation, this.now() + delay);
      this.schedule(() => {
        if (epoch === this.epoch) this.store.touchColumn(status);
      }, delay);
    }
  }

  /**
   * Moves `task` optimistically. `message` (optional) explains the status
   * change; the daemon keeps it in the item's history (ARCHITECTURE §3).
   * `ifVersion` (a picker's write queue) replaces the card's version as the
   * precondition when the queue knows a newer one.
   */
  async move(task: ItemId, toStatus: StatusId, position: Position, message?: string, ifVersion?: number): Promise<MoveResult> {
    if (this.disposed) return failed(ignoredMoveError("the board view is closed"));
    const card = this.store.card(task);
    if (this.store.isStale(toStatus) || (card !== undefined && this.store.isStale(card.status_id))) {
      return failed(new Error("the column is being refreshed; try again in a moment"));
    }
    let ticket: MoveTicket | undefined;
    try {
      ticket = this.store.beginOptimisticMove(task, toStatus, position);
    } catch (error) {
      return failed(error);
    }
    if (ticket === undefined || card === undefined) {
      return failed(ignoredMoveError("item is unavailable or already moving"));
    }
    const epoch = this.epoch;
    const membership = this.store.membershipMark;
    try {
      const result = await this.call("move_item", {
        item: task,
        to: { status: toStatus, position },
        if_version: Math.max(card.version, ifVersion ?? 0),
        ...(message !== undefined && message.trim() !== "" ? { message } : {}),
      });
      // The daemon applied the move: whatever happened to the view meanwhile,
      // this is a success, never an error for the user.
      // A reload started while the move was in flight (a new board epoch): the
      // response places nothing. The snapshot, or the move's own event that
      // the stream delivers after it, shows where the card is.
      this.notifyMoved(result);
      if (epoch !== this.epoch || this.disposed) return { ok: true };
      if (!this.acceptCursor(result.cursor, epoch)) return { ok: true };
      const settled = this.store.completeOptimisticMove(ticket, result.item, cursorSeq(result.cursor));
      for (const column of settled.refresh) void this.reloadRerankedColumn(column.status, column.generation, epoch);
      this.reloadOnOverflow();
      return { ok: true };
    } catch (error) {
      if (epoch !== this.epoch) return failed(error);
      const rollback = this.store.failOptimisticMove(ticket);
      // A column re-ranked or rebuilt while the move was in flight: re-pull
      // both columns (old contents stay visible, marked stale, meanwhile).
      for (const column of rollback.refresh) void this.reloadRerankedColumn(column.status, column.generation, epoch);
      this.reloadOnOverflow();
      if (hasCode(error, "snapshot_required")) {
        await this.resetQuietly();
      } else if (isNotMember(error)) {
        // Nothing changed on the board: the agent has to join it first.
        this.store.markNotMember(membership);
      } else if (ownerOnlyOwner(error) !== undefined) {
        // The move policy refused it: the agent is not an admin. The item may
        // have changed hands meanwhile, so it is re-read like any conflict.
        this.store.markNotAdmin(membership);
        if (rollback.outcome === "restored") await this.repullConflictedItem(task, epoch);
      } else if (hasCode(error, "conflict") && rollback.outcome === "restored") {
        // Another change won: fetch the item's newer version. After a
        // "refresh" rollback the columns' fresh pages decide instead.
        await this.repullConflictedItem(task, epoch);
      }
      return failed(error);
    }
  }

  /**
   * Sets a card's priority (the quick picker) optimistically, under the
   * caller's idempotency key: the card shows it at once; the answer and the
   * item's events then apply by version, and a refusal puts back the newest
   * priority the board knows (`not_a_member` also shows the join prompt).
   * The write carries `ifVersion` (the pickers' write queue passes the
   * item's version), so a change by another client meanwhile is a conflict.
   */
  async setPriority(task: ItemId, priority: Priority, key: string, ifVersion: number): Promise<MoveResult> {
    const token = this.disposed ? undefined : this.store.beginPriority(task, priority);
    if (token === undefined) return failed(ignoredMoveError("item is unavailable"));
    const epoch = this.epoch;
    const membership = this.store.membershipMark;
    try {
      const result = await this.call("update_item", { item: task, priority, if_version: ifVersion }, undefined, { idempotency_key: key });
      // After a reload the snapshot (and the write's own event) decide.
      const current = this.acceptCursor(result.cursor, epoch);
      this.store.settlePriority(task, token, current ? { card: result.item, seq: cursorSeq(result.cursor) } : undefined);
      return { ok: true };
    } catch (error) {
      this.store.settlePriority(task, token);
      if (isNotMember(error) && !this.disposed) this.store.markNotMember(membership);
      return failed(error);
    }
  }

  /**
   * Joins the board as the signed-in agent. The result carries the board with
   * its current instructions and the cursor of the join, so the membership
   * shown is never older than what the stream says afterwards.
   */
  async join(): Promise<void> {
    if (this.disposed) return;
    const epoch = this.epoch;
    const result = await this.call("join_board", { board: this.board });
    if (!this.acceptCursor(result.cursor, epoch)) return;
    this.store.applyBoard(result.board);
    this.store.applyMembership(true, cursorSeq(result.cursor));
  }

  /**
   * Creates an item of the view's kind on this board (`create_item`) under
   * the caller's idempotency key, so a retry of the same draft (a double
   * submit, a lost answer) creates one item. The answer's card is merged by
   * version, like a fetched item, and the `item_created` event, whichever
   * arrives first, places it once and counts it once: only the event moves
   * the column's total. A refusal for want of membership shows the join
   * prompt.
   */
  async createItem(params: CreateDraft, key: string): Promise<CreateResult> {
    if (this.disposed) return { ok: false, notMember: false, error: new Error("the board view is closed") };
    const epoch = this.epoch;
    const membership = this.store.membershipMark;
    try {
      const result = await this.call("create_item", { ...params, board: this.board, kind: this.kind }, undefined, { idempotency_key: key });
      if (this.acceptCursor(result.cursor, epoch)) this.store.applyFetchedItem(result.item, result.cursor);
      return { ok: true, item: result.item, written: result };
    } catch (error) {
      const notMember = isNotMember(error);
      if (notMember && !this.disposed) this.store.markNotMember(membership);
      return { ok: false, notMember, error };
    }
  }

  /**
   * Saves the board's instructions, edited from `baseVersion`. With
   * `guarded` (the daemon announces `board.instructions_edit`) it is one
   * write, `update_board { instructions, if_instructions_version }`: a change
   * since the editor's base (another save, an agent's append) is refused
   * with `conflict/instructions_version_mismatch`, and the board is then read
   * for the newer text (the caller keeps the draft). An older daemon has no
   * precondition, so the board is read first and a newer version is a
   * conflict; that check and the write are two requests, so a change landing
   * between them is not caught.
   */
  async saveInstructions(text: string, baseVersion: number, guarded = false): Promise<InstructionsSave> {
    if (this.disposed) throw new Error("the board view is closed");
    const epoch = this.epoch;
    const membership = this.store.membershipMark;
    const newer = async (): Promise<InstructionsSave> => {
      const current = await this.call("get_board", { board: this.board });
      if (this.acceptCursor(current.cursor, epoch)) this.store.applyBoard(current.board);
      return { ok: false, version: current.board.instructions_version, text: current.board.instructions };
    };
    if (!guarded) {
      const pre = await newer();
      if (pre.version !== baseVersion) return pre;
    }
    let result;
    try {
      result = await this.call("update_board", { board: this.board, instructions: text, ...(guarded ? { if_instructions_version: baseVersion } : {}) });
    } catch (error) {
      if (isAdminRequired(error) && !this.disposed) this.store.markNotAdmin(membership);
      if (guarded && conflictReason(error) === "instructions_version_mismatch") return newer();
      throw error;
    }
    if (this.acceptCursor(result.cursor, epoch)) this.store.applyBoard(result.board);
    return { ok: true, version: result.board.instructions_version };
  }

  /**
   * A write sent while membership knowledge was at `mark` (`store.membershipMark`)
   * was refused with `conflict/not_a_member`: shows the join prompt.
   */
  refusedNotMember(mark: number): void {
    if (!this.disposed) this.store.markNotMember(mark);
  }

  /**
   * A write sent while membership knowledge was at `mark` was refused for
   * want of the admin role (`forbidden/admin_required`, `conflict/owner_only`):
   * hides the admin-only controls.
   */
  refusedNotAdmin(mark: number): void {
    if (!this.disposed) this.store.markNotAdmin(mark);
  }

  /**
   * Merges this board's cards read by another query at `cursor` (the unified
   * view's server pages, which reload after a `column_reranked`): strictly
   * newer versions, or an equal one carrying a fresh rank for a card whose
   * rank went stale, placed when they fall in a loaded column's range and
   * held otherwise.
   * Returns false, merging nothing, while the board has no snapshot or is
   * reloading (the caller reloads its pages after the board's reload), or
   * when the cursor is another store's (which reloads the board).
   */
  applyForeignCards(cards: readonly ItemCard[], cursor: Cursor): boolean {
    if (this.disposed || this.store.boardDeleted || this.store.boardUnavailable || this.snapshotLoading || this.store.storeId === null) return false;
    if (!this.acceptCursor(cursor, this.epoch)) return false;
    for (const card of cards) this.store.applyHeldCard(card, cursor);
    this.reloadOnOverflow();
    this.repullIncomplete(this.epoch, true);
    return true;
  }

  /**
   * Seeds the store from a `BoardSummary` and a cursor from a
   * `get_unified_column` page, so `applyForeignCards` can run before a full
   * snapshot lands.  Does nothing once the board has a snapshot, is loading
   * one, or is disposed.  Does NOT fire reload listeners (calling code queues
   * the stream restart explicitly when needed).
   */
  initFromSummary(summary: BoardSummary, cursor: Cursor): void {
    if (this.disposed || this.snapshotLoading || this.store.storeId !== null) return;
    this.board = summary.id;
    this.store.applyLightBoard(summary, cursor, summary.viewer_role);
  }

  /**
   * Loads the board's real task statuses once while in light-init mode (no full
   * snapshot or cards fetched). Deduplicated per board.
   */
  ensureLightStatuses(): Promise<void> {
    if (this.disposed || !this.store.hasLightInit || this.store.hasRealStatuses) return Promise.resolve();
    if (this.lightStatusesReq !== null) return this.lightStatusesReq;
    const epoch = this.epoch;
    const req = this.call("list_statuses", { board: this.board, kind: this.kind })
      .then((res) => {
        if (!this.disposed && epoch === this.epoch && this.store.hasLightInit) {
          this.store.applyLightStatuses(res.statuses);
        }
      })
      .catch(() => {
        if (this.lightStatusesReq === req) this.lightStatusesReq = null;
      });
    this.lightStatusesReq = req;
    return req;
  }

  /**
   * Loads the board's label catalog once while in light-init mode (no full
   * snapshot or cards fetched). Deduplicated per board.
   */
  ensureLightLabels(): Promise<void> {
    if (this.disposed || !this.store.hasLightInit) return Promise.resolve();
    if (this.lightLabelsReq !== null) return this.lightLabelsReq;
    const epoch = this.epoch;
    const req = (async () => {
      let after: PageToken | undefined;
      const all: Label[] = [];
      for (let page = 0; page < 10; page += 1) {
        const res = await this.call("list_labels", { board: this.board, limit: 100, after });
        if (this.disposed || epoch !== this.epoch || !this.store.hasLightInit) return;
        all.push(...res.items);
        if (res.next === undefined) break;
        after = res.next;
      }
      this.store.applyLightLabels(all);
    })().catch(() => {
      if (this.lightLabelsReq === req) this.lightLabelsReq = null;
    });
    this.lightLabelsReq = req;
    return req;
  }

  onReloaded(fn: (cursor: Cursor) => void): () => void {
    this.reloadListeners.add(fn);
    return () => this.reloadListeners.delete(fn);
  }

  /**
   * Listens to the daemon's answers to this view's accepted moves (the item
   * panel applies them; a `cleared_relation` says a former duplicate reopened).
   */
  onMoved(fn: (written: ItemWritten) => void): () => void {
    this.moveListeners.add(fn);
    return () => this.moveListeners.delete(fn);
  }

  private notifyMoved(written: ItemWritten): void {
    if (this.disposed) return;
    for (const listener of this.moveListeners) {
      try { listener(written); } catch { /* A listener cannot interrupt the move. */ }
    }
  }

  /** Sends an RPC that `dispose` aborts. */
  private call: Rpc = (method, params, _signal, meta) => {
    if (this.disposed) return Promise.reject(new Error("the board view is closed"));
    return this.rpc(method, params, this.abort.signal, meta);
  };



  /** Runs `fn` after `ms` unless the controller is disposed first. */
  private schedule(fn: () => void, ms: number): void {
    if (this.disposed) return;
    const handle = this.setTimer(() => {
      this.timers.delete(handle);
      if (!this.disposed) fn();
    }, ms);
    this.timers.add(handle);
  }

  /** Resolves true after `ms`, or false as soon as the controller is disposed. */
  private sleep(ms: number): Promise<boolean> {
    if (this.disposed) return Promise.resolve(false);
    return new Promise((resolve) => {
      const wake = (awake: boolean): void => {
        this.sleepers.delete(wake);
        resolve(awake);
      };
      this.sleepers.add(wake);
      this.schedule(() => wake(true), ms);
    });
  }

  private startLoad(initialEvents: EventEnvelope[] = []): Promise<void> {
    if (this.disposed) return Promise.resolve();
    const epoch = ++this.epoch;
    this.snapshotLoading = true;
    this.store.setReloading(true);
    this.bufferedEvents = [...initialEvents];
    return this.fetchSnapshot(epoch, 0, 0);
  }

  /**
   * Fetches and applies a snapshot. Transient failures retry with backoff
   * for as long as this load is current, with the store marked out of sync;
   * the view reopens its stream from the snapshot's cursor once one lands.
   * Only permanent errors reject.
   */
  private async fetchSnapshot(epoch: number, retries: number, failures: number): Promise<void> {
    if (this.disposed || epoch !== this.epoch) return;
    try {
      const snapshot = await this.call("get_board_view", { board: this.board, kind: this.kind, per_status: this.perStatus });
      if (epoch !== this.epoch) return;
      this.board = snapshot.board.id;
      this.store.applySnapshot(snapshot, this.rewound);
      this.rewound = false;
      if (this.store.self !== null && snapshot.viewer_role !== undefined) {
        this.store.setMembershipFailed(false);
        this.store.applyMembership(true, cursorSeq(snapshot.cursor), snapshot.viewer_role);
      } else {
        void this.loadMembership(epoch);
      }
      if (this.projectList) void this.loadProjects(epoch);
      this.snapshotLoading = false;
      const cursor = snapshot.cursor;
      for (const listener of this.reloadListeners) {
        try { listener(cursor); } catch { /* A view callback cannot interrupt reconciliation. */ }
      }
      this.drainBufferedEvents();
    } catch (error) {
      if (this.disposed || epoch !== this.epoch) return;
      if (hasCode(error, "snapshot_required") && retries < 1) {
        await this.fetchSnapshot(epoch, retries + 1, failures);
        return;
      }
      if (hasCode(error, "not_found") && this.onUnavailable !== undefined) {
        this.suspendGrant();
        return;
      }
      if (hasCode(error, "not_found") && this.store.board() !== null) {
        this.store.markBoardDeleted();
        this.dispose();
        return;
      }
      if (isPermanent(error)) {
        this.snapshotLoading = false;
        this.store.setOutOfSync(this.store.board() !== null);
        this.store.setReloading(false);
        throw error;
      }
      this.store.setOutOfSync(true);
      const awake = await this.sleep(backoff(SNAPSHOT_BACKOFF_MS, failures + 1));
      if (!awake || epoch !== this.epoch) return;
      await this.fetchSnapshot(epoch, 0, failures + 1);
    }
  }

  private drainBufferedEvents(): void {
    const buffered = this.bufferedEvents.sort((a, b) => a.seq - b.seq);
    this.bufferedEvents = [];
    for (const event of buffered) {
      if (event.seq <= this.store.lastSeq || this.isOtherBoard(event)) continue;
      if (cursorStoreId(event.cursor) !== this.store.storeId) {
        void this.startLoad().catch(() => undefined);
        return;
      }
      this.applyReadyEvent(event);
    }
  }

  private applyReadyEvent(event: EventEnvelope): void {
    const effect = this.store.applyEvent(event);
    if (this.store.boardDeleted) {
      this.dispose();
      return;
    }
    if (effect.refreshBoard) void this.refreshBoard(this.epoch);
    if (effect.rerank !== undefined) void this.reloadRerankedColumn(effect.rerank.status, effect.rerank.generation, this.epoch);
    if (effect.reload || this.store.takeReloadRequest()) void this.startLoad().catch(() => undefined);
    const scoped = isRecord(event.data) && event.data.dependency_counts_omitted === true;
    this.repullIncomplete(this.epoch, scoped);
  }

  private repullIncomplete(epoch: number, scoped: boolean): void {
    for (const id of this.store.takeIncomplete()) void this.repullConflictedItem(id, epoch, true, scoped);
  }

  /**
   * Re-pulls a re-ranked column from its first page, with the normal page
   * size; later pages load on scroll as usual. Until it succeeds the column
   * keeps its old contents, marked stale, and the re-pull retries with backoff.
   */
  private async reloadRerankedColumn(status: StatusId, generation: number, epoch: number): Promise<void> {
    if (this.disposed || epoch !== this.epoch || !this.store.beginRerankPage(status, generation)) return;
    try {
      const page = await this.call("list_items", {
        board: this.board,
        kind: this.kind,
        status,
        limit: this.perStatus,
      });
      if (epoch !== this.epoch) return;
      if (!this.acceptCursor(page.cursor, epoch)) return;
      if (this.store.applyPage(status, generation, page)) {
        this.reloadOnOverflow();
        this.repullIncomplete(epoch, true);
      }
    } catch (error) {
      if (epoch !== this.epoch) return;
      if (hasCode(error, "snapshot_required")) {
        this.store.failPage(status, generation, this.now());
        await this.resetQuietly();
        return;
      }
      if (isPermanent(error)) {
        // Retrying cannot help (the column or board is gone); stop here.
        this.store.failPage(status, generation, undefined);
        return;
      }
      const delay = backoff(REPULL_BACKOFF_MS, this.store.failures(status) + 1);
      this.store.failPage(status, generation, this.now() + delay);
      this.schedule(() => void this.reloadRerankedColumn(status, generation, epoch), delay);
    }
  }

  /**
   * Reads the signed-in agent's membership after a snapshot. Members are
   * listed by agent id, so the read stops at the page that would hold it.
   * A failure (an error, or no answer within the page budget) leaves the
   * membership unknown and says so (`store.membershipFailed`, offering
   * `retryMembership`): moves stay possible and the daemon's `not_a_member`
   * answer shows the join prompt instead, but the settings page stays
   * read-only until the role is known. A read superseded by a reload
   * reports nothing.
   */
  private async loadMembership(epoch: number): Promise<void> {
    const self = this.store.self;
    if (self === null) return;
    this.store.setMembershipFailed(false);
    const failed = (): void => {
      if (!this.disposed && epoch === this.epoch) this.store.setMembershipFailed(true);
    };
    try {
      let after: string | undefined;
      for (let page = 0; page < MAX_SIDE_PAGES; page += 1) {
        const result = await this.call("list_members", { board: this.board, limit: SIDE_PAGE, after });
        if (!this.acceptCursor(result.cursor, epoch)) return;
        const row = result.items.find((member) => member.agent.id === self);
        const found = row !== undefined;
        const last = result.items[result.items.length - 1]?.agent.id;
        if (found || result.next === undefined || (last !== undefined && last > self)) {
          // A row without a role (the field defaults to `member`) is a member's.
          this.store.applyMembership(found, cursorSeq(result.cursor), row?.role ?? "member");
          return;
        }
        after = result.next;
      }
      failed();
    } catch {
      // Unknown membership; see above.
      failed();
    }
  }

  /** Reads the signed-in agent's membership again after a failed read (the view's Retry). */
  retryMembership(): void {
    if (this.disposed || this.snapshotLoading) return;
    void this.loadMembership(this.epoch);
  }

  /** Reads the board's projects for the task view's project filter; events keep it current. */
  private async loadProjects(epoch: number): Promise<void> {
    try {
      let after: string | undefined;
      for (let page = 0; page < MAX_SIDE_PAGES; page += 1) {
        const result = await this.call("list_items", { board: this.board, kind: "project", limit: SIDE_PAGE, after });
        if (!this.acceptCursor(result.cursor, epoch)) return;
        this.store.applyProjects(result.items);
        if (result.next === undefined) return;
        after = result.next;
      }
    } catch {
      // The filter lists what it has; a later snapshot reads again.
    }
  }

  /**
   * Re-pulls the board for its instructions, which events never carry. A
   * transient failure retries with backoff while the held text is still
   * stale, so the view never settles on old instructions as current.
   */
  private async refreshBoard(epoch: number, failures = 0): Promise<void> {
    try {
      const result = await this.call("get_board", { board: this.board });
      if (!this.acceptCursor(result.cursor, epoch)) return;
      this.store.applyBoard(result.board);
    } catch (error) {
      if (epoch !== this.epoch || this.disposed) return;
      if (hasCode(error, "snapshot_required")) {
        await this.resetQuietly();
        return;
      }
      if (isPermanent(error)) return;
      const awake = await this.sleep(backoff(REPULL_BACKOFF_MS, failures + 1));
      if (awake && epoch === this.epoch && this.store.instructionsStale()) await this.refreshBoard(epoch, failures + 1);
    }
  }

  /**
   * Fetches an item's newer version after a conflict. Like a move response, it
   * places the card only if no column was re-ranked, refreshed or rebuilt
   * while it was in flight (the store's generation mark is unchanged), and
   * only by the strictly-newer version rule. Otherwise it is dropped: the
   * conflicting change's own event, and the columns' fresh pages, decide.
   */
  private async repullConflictedItem(item: ItemId, epoch: number, incomplete = false, scoped = false): Promise<void> {
    const mark = this.store.generationMark;
    // A read for an incomplete event is dropped only when the column that receives the card changed meanwhile.
    const columns = incomplete ? this.store.columnGenerations() : undefined;
    try {
      const result = await this.call("get_item", { item });
      if (epoch !== this.epoch) return;
      if (!this.acceptCursor(result.cursor, epoch)) return;
      if (columns === undefined) {
        if (this.store.generationMark !== mark) return;
      } else {
        // The column that receives the card must have been observed when the read began, and must not have changed.
        const seen = columns.get(result.item.status_id);
        if (seen === undefined || this.store.columnGeneration(result.item.status_id) !== seen) return;
      }
      this.store.applyFetchedItem(result.item, result.cursor);
      this.reloadOnOverflow();
    } catch (error) {
      if (epoch !== this.epoch || this.disposed) return;
      if (hasCode(error, "snapshot_required")) await this.resetQuietly();
      else if (scoped && !isPermanent(error)) await this.startLoad().catch(() => undefined);
    }
  }

  private acceptCursor(cursor: Cursor, epoch: number): boolean {
    if (this.disposed || epoch !== this.epoch) return false;
    if (this.store.storeId !== null && cursorStoreId(cursor) === this.store.storeId) return true;
    void this.startLoad().catch(() => undefined);
    return false;
  }

  private isOtherBoard(event: EventEnvelope): boolean {
    if (event.board === undefined) return false;
    const currentId = this.store.board()?.id;
    if (currentId !== undefined) return event.board !== currentId;
    return this.board.startsWith("brd_") && event.board !== this.board;
  }

  private reloadOnOverflow(): void {
    if (this.store.takeReloadRequest()) void this.startLoad().catch(() => undefined);
  }

  private async resetQuietly(): Promise<void> {
    try { await this.reset(); } catch { /* The caller still reports its original RPC failure. */ }
  }
}
