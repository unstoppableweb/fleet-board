// Drives an InboxStore: the initial cursor read, `inbox_counts`, the private
// stream's events, access checks, and count corrections. Message paging,
// sorting, and body caching attach from the lazy inbox panel chunk.
import { errorCode } from "../api/client";
import {
  cursorStoreId,
  type Cursor,
  type InboxEventEnvelope,
  type ParamsOf,
  type ResultOf,
  type Rpc,
} from "../api/types";
import { InboxStore, inboxEventMessage, type InboxStoreSink } from "./inbox";

export interface InboxOptions {
  /** How many requests the API client has sent (`ApiClient.sent`), for dropping stale counts. */
  sent?: () => number;
  /** Delay after the last event before the count is confirmed with `inbox_counts`. */
  confirmDelay?: number;
  now?: () => number;
  setTimer?: (fn: () => void, ms: number) => unknown;
  clearTimer?: (handle: unknown) => void;
  compareBoards?: (signal: AbortSignal) => Promise<void>;
  onGateChange?: (open: boolean) => void;
}

export interface InboxSink extends InboxStoreSink {
  readonly pageSize: number;
  onLoadStart(): void;
  onAccessInvalidated(): void;
  onInitialPage(page: ResultOf<"list_inbox">): void;
}

type InboxMethod = "list_inbox" | "inbox_counts" | "read_messages" | "mark_read" | "get_agent" | "get_item" | "get_board";

const RELOAD_BACKOFF_MS = 1_000;
const MAX_BACKOFF_MS = 30_000;
const READ_LIMIT_MS = 5_000;
const CHECK_LIMIT_MS = 60_000;

export class InboxController {
  readonly store = new InboxStore();
  private readonly sent: () => number;
  private readonly confirmDelay: number;
  readonly now: () => number;
  private readonly setTimer: (fn: () => void, ms: number) => unknown;
  private readonly clearTimer: (handle: unknown) => void;
  private epoch = 0;
  private accessGeneration = 0;
  private disposed = false;
  private readonly abort = new AbortController();
  private loadAbort?: AbortController;
  readonly signal = this.abort.signal;
  private loadError = false;
  private loading = false;
  private reloadQueued = false;
  private overflowRuns = 0;
  private reloadFailures = 0;
  private reloadTimer: unknown = null;
  private accessTimer: unknown = null;
  private confirmTimer: unknown = null;
  /** `sent()` when the last event was applied: a count from a request sent before it is stale. */
  private eventMark = 0;
  /** Request number whose `X-Board-Unread` header is skipped (the first lazy unread page). */
  private ignoredHeader = 0;
  /** Requests sent by this controller, the request clock when no `sent` is given. */
  private ownSent = 0;
  private readonly reloadListeners = new Set<(cursor: Cursor) => void>();
  private sink: InboxSink | null = null;

  constructor(private readonly rpc: Rpc, private readonly options: InboxOptions = {}) {
    this.sent = options.sent ?? (() => this.ownSent);
    this.confirmDelay = options.confirmDelay ?? 250;
    this.now = options.now ?? Date.now;
    this.setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.clearTimer = options.clearTimer ?? ((handle) => clearTimeout(handle as ReturnType<typeof setTimeout>));
  }

  get isDisposed(): boolean {
    return this.disposed;
  }

  get accessEpoch(): number {
    return this.accessGeneration;
  }

  /** Identifies the snapshot a read-state write applies to. */
  get snapshotEpoch(): number {
    return this.epoch;
  }

  get isLoading(): boolean {
    return this.loading;
  }

  get loadFailed(): boolean {
    return this.loadError;
  }

  attach(sink: InboxSink | null): void {
    this.sink = sink;
    this.store.attach(sink);
  }

  /** Called with the list's cursor after every (re)load: (re)open the private stream from it. */
  onReloaded(fn: (cursor: Cursor) => void): () => void {
    this.reloadListeners.add(fn);
    return () => this.reloadListeners.delete(fn);
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.epoch += 1;
    this.abort.abort();
    this.loadAbort?.abort();
    if (this.accessTimer !== null) this.clearTimer(this.accessTimer);
    if (this.reloadTimer !== null) this.clearTimer(this.reloadTimer);
    if (this.confirmTimer !== null) this.clearTimer(this.confirmTimer);
    this.reloadListeners.clear();
    this.attach(null);
  }

  /**
   * Reads the initial stream cursor and count, then tells the view to stream
   * from that cursor. Also runs on a stream `reset`, a 410 or a foreign store.
   */
  async load(retry = false): Promise<void> {
    if (this.disposed || this.boardCheckStopped !== retry) return;
    if (retry) this.overflowRuns = 0;
    const compare = this.options.compareBoards;
    if (compare && this.loading) {
      this.reloadQueued = true; if (this.store.cursor) this.startAccessCheck();
      this.invalidateAccess(); return this.store.changed();
    }
    const epoch = ++this.epoch;
    this.reloadQueued = false;
    this.loadAbort?.abort();
    const request = compare ? new AbortController() : undefined;
    this.loadAbort = request;
    if (request && this.store.cursor) this.startAccessCheck();
    this.loading = true;
    this.loadError = false;
    this.sink?.onLoadStart();
    if (this.reloadTimer !== null) {
      this.clearTimer(this.reloadTimer);
      this.reloadTimer = null;
    }
    // A gap in the stream can hide a change in board access.
    this.invalidateAccess();
    this.store.changed();
    const attached = this.sink !== null;
    const pageSize = this.sink?.pageSize ?? 1;
    try {
      const read = (signal?: AbortSignal) => this.call("list_inbox", { unread_only: true, limit: pageSize }, signal);
      const limit = this.store.cursor || this.reloadFailures || this.accessTimer !== null ? CHECK_LIMIT_MS : READ_LIMIT_MS;
      const page = await (request ? this.withDeadline(request, read, limit) : read());
      if (epoch !== this.epoch) return;
      if (request && compare) {
        this.startAccessCheck();
        await this.withDeadline(request, compare, CHECK_LIMIT_MS);
      }
      if (epoch !== this.epoch) return;
      if (this.finishOverflowRun()) return;
      if (this.reloadQueued) {
        this.loading = false; this.reloadFailures = 0; return this.load();
      }
      if (this.accessTimer !== null) this.clearTimer(this.accessTimer);
      this.accessTimer = null;
      this.loadError = false;
      this.loading = false;
      this.reloadFailures = 0;
      this.store.reset(page.cursor);
      if (attached) this.sink?.onInitialPage(page);
      for (const fn of [...this.reloadListeners]) fn(page.cursor);
      void this.refreshCount();
    } catch (error) {
      if (epoch !== this.epoch || this.disposed) return;
      this.loading = false;
      if (errorCode(error) === "unauthorized") throw error;
      if (this.finishOverflowRun()) return;
      this.reloadQueued = false;
      if (request && !this.store.cursor) this.options.onGateChange?.(true);
      this.loadError = true;
      this.store.changed();
      this.reloadFailures += 1;
      const delay = Math.min(MAX_BACKOFF_MS, RELOAD_BACKOFF_MS * 2 ** (this.reloadFailures - 1));
      this.reloadTimer = this.setTimer(() => {
        this.reloadTimer = null;
        void this.load().catch(() => undefined);
      }, delay);
    }
  }

  get boardCheckStopped(): boolean { return this.overflowRuns === 3; }

  private finishOverflowRun(): boolean {
    this.overflowRuns = this.reloadQueued ? this.overflowRuns + 1 : 0;
    if (!this.boardCheckStopped) return false;
    this.loading = false;
    this.startAccessCheck();
    this.store.changed();
    return true;
  }

  private startAccessCheck(): void {
    this.accessTimer ??= this.setTimer(() => this.options.onGateChange?.(false), READ_LIMIT_MS);
  }

  private async withDeadline<T>(request: AbortController, read: (signal: AbortSignal) => Promise<T>, ms: number): Promise<T> {
    const { signal } = request;
    signal.throwIfAborted();
    const timer = this.setTimer(() => request.abort(), ms);
    try {
      return await new Promise<T>((resolve, reject) => {
        signal.onabort = () => reject(signal.reason);
        read(signal).then(resolve, reject);
      });
    } finally {
      this.clearTimer(timer);
      signal.onabort = null;
    }
  }

  private invalidateAccess(): void {
    this.accessGeneration += 1;
    this.sink?.onAccessInvalidated();
  }

  /** Applies one private stream event; an event from another store re-lists. */
  applyEvent(event: InboxEventEnvelope): void {
    if (this.disposed) return;
    const storeId = this.store.storeId;
    const currentStore = storeId === cursorStoreId(event.cursor);
    if (currentStore && event.seq > this.store.seq && event.kind === "message_received" &&
        inboxEventMessage(event.data)?.topic === "member_removed") {
      // An item can have moved since its message was recorded.
      this.invalidateAccess();
      if (this.loading) this.store.changed();
    }
    if (this.loading) return;
    if (event.kind === "reset" || (storeId !== null && !currentStore)) {
      void this.load().catch(() => undefined);
      return;
    }
    if (this.store.applyEvent(event) === "duplicate" || event.kind === "favorites_changed") return;
    this.eventMark = this.sent();
    this.scheduleConfirm();
  }

  /**
   * An `X-Board-Unread` count from the response to request number
   * `request`: taken unless an event was applied after that request was sent
   * (then the count may predate it, and a confirmation is due anyway).
   */
  unreadFromHeader(count: number, request: number): void {
    if (this.disposed || this.loading || request <= this.eventMark || request === this.ignoredHeader) return;
    this.store.setUnread(count);
  }

  call<M extends InboxMethod>(method: M, params: ParamsOf<M>, signal = this.signal, ignoreUnread = false): Promise<ResultOf<M>> {
    this.ownSent += 1;
    const pending = this.rpc(method, params, signal);
    if (ignoreUnread) this.ignoredHeader = this.sent();
    return pending;
  }

  private scheduleConfirm(): void {
    if (this.confirmTimer !== null) this.clearTimer(this.confirmTimer);
    this.confirmTimer = this.setTimer(() => {
      this.confirmTimer = null;
      void this.refreshCount();
    }, this.confirmDelay);
  }

  /** Reads `inbox_counts`; a count older than the last applied event is dropped. */
  async refreshCount(): Promise<void> {
    if (this.disposed) return;
    const epoch = this.epoch;
    try {
      const pending = this.call("inbox_counts", {});
      // This request's number: an event applied after it was sent wins.
      const mark = this.sent();
      const counts = await pending;
      if (epoch !== this.epoch || mark <= this.eventMark) return;
      this.store.setUnread(counts.unread);
    } catch {
      // The next event or response header corrects the count.
    }
  }
}
