// Drives an InboxStore: the first `list_inbox` page and `inbox_counts`, the
// private stream's events, paging (unread messages first, then the rest),
// reads, "mark all read", count corrections. Framework-agnostic and unit-tested.
import { errorCode, isApiError } from "../api/client";
import {
  cursorStoreId,
  type Cursor,
  type InboxEventEnvelope,
  type Message,
  type MessageId,
  type ParamsOf,
  type ResultOf,
  type Rpc,
} from "../api/types";
import { InboxStore, ids, inboxEventMessage } from "./inbox";

export interface InboxOptions {
  pageSize?: number;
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

type InboxMethod = "list_inbox" | "inbox_counts" | "read_messages" | "mark_read" | "get_agent" | "get_item" | "get_board";
type Phase = "unread" | "all" | "done";

const RELOAD_BACKOFF_MS = 1_000;
const MAX_BACKOFF_MS = 30_000;
const READ_LIMIT_MS = 5_000;
const CHECK_LIMIT_MS = 60_000;

export class InboxController {
  readonly store = new InboxStore();
  private readonly pageSize: number;
  private readonly sent: () => number;
  private readonly confirmDelay: number;
  private readonly now: () => number;
  private readonly setTimer: (fn: () => void, ms: number) => unknown;
  private readonly clearTimer: (handle: unknown) => void;
  private epoch = 0;
  private accessGeneration = 0;
  private disposed = false;
  private readonly abort = new AbortController();
  private loadAbort?: AbortController;
  readonly signal = this.abort.signal;
  private phase: Phase = "unread";
  private next: string | undefined;
  private paging = false;
  private pageError = false;
  private loading = false;
  private reloadFailures = 0;
  private reloadTimer: unknown = null;
  private accessTimer: unknown = null;
  private confirmTimer: unknown = null;
  /** `sent()` when the last event was applied: a count from a request sent before it is stale. */
  private eventMark = 0;
  private readonly bodies = new Map<MessageId, Message>();
  /** Requests sent by this controller, the request clock when no `sent` is given. */
  private ownSent = 0;
  private readonly reloadListeners = new Set<(cursor: Cursor) => void>();

  constructor(private readonly rpc: Rpc, private readonly options: InboxOptions = {}) {
    this.pageSize = options.pageSize ?? 50;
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

  /** Whether older messages remain to be paged in. */
  get hasMore(): boolean {
    return this.phase !== "done";
  }

  get isPaging(): boolean {
    return this.paging;
  }

  get pageFailed(): boolean {
    return this.pageError;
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
  }

  /**
   * Lists the first page (unread messages) and reads the count, then tells
   * the view to stream from the list's cursor. Also the reset path: a
   * stream `reset`, a 410 or an event from another store.
   */
  async load(): Promise<void> {
    if (this.disposed) return;
    const epoch = ++this.epoch;
    const compare = this.options.compareBoards;
    this.loadAbort?.abort();
    const request = compare ? new AbortController() : undefined;
    this.loadAbort = request;
    if (request && this.store.cursor) this.startAccessCheck();
    this.loading = true;
    // A page in flight belongs to the old epoch, and its `finally` leaves
    // `paging` alone; the new epoch starts with no page loading.
    this.paging = false;
    if (this.reloadTimer !== null) {
      this.clearTimer(this.reloadTimer);
      this.reloadTimer = null;
    }
    // A gap in the stream can hide a change in board access.
    this.invalidateAccess();
    this.store.changed();
    try {
      const read = (signal?: AbortSignal) => this.call("list_inbox", { unread_only: true, limit: this.pageSize }, signal);
      const limit = this.store.cursor || this.reloadFailures ? CHECK_LIMIT_MS : READ_LIMIT_MS;
      const page = await (request ? this.withDeadline(request, read, limit) : read());
      if (epoch !== this.epoch) return;
      if (request && compare) {
        this.startAccessCheck();
        await this.withDeadline(request, compare, CHECK_LIMIT_MS);
      }
      if (epoch !== this.epoch) return;
      if (this.accessTimer !== null) this.clearTimer(this.accessTimer);
      this.accessTimer = null;
      this.phase = page.next ? "unread" : "all";
      this.next = page.next;
      this.pageError = false;
      this.store.reset(page.cursor);
      this.store.applyPage(page.items);
      this.loading = false;
      this.reloadFailures = 0;
      for (const fn of [...this.reloadListeners]) fn(page.cursor);
      void this.refreshCount();
      // Few unread messages: show the newest read ones under them.
      if (this.phase === "all") void this.loadMore();
    } catch (error) {
      if (epoch !== this.epoch || this.disposed) return;
      this.loading = false;
      if (errorCode(error) === "unauthorized") throw error;
      if (request && !this.store.cursor) {
        this.options.onGateChange?.(true);
        this.pageError = true;
        this.store.changed();
      }
      this.reloadFailures += 1;
      const delay = Math.min(MAX_BACKOFF_MS, RELOAD_BACKOFF_MS * 2 ** (this.reloadFailures - 1));
      this.reloadTimer = this.setTimer(() => {
        this.reloadTimer = null;
        void this.load().catch(() => undefined);
      }, delay);
    }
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
    this.bodies.clear();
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
    if (event.kind === "reset") {
      void this.load().catch(() => undefined);
      return;
    }
    if (storeId !== null && !currentStore) {
      void this.load().catch(() => undefined);
      return;
    }
    if (this.store.applyEvent(event) === "duplicate" || event.kind === "favorites_changed") return;
    if (event.kind === "messages_removed") {
      for (const id of ids(event.data)) this.bodies.delete(id);
    }
    this.eventMark = this.sent();
    this.scheduleConfirm();
  }

  /**
   * An `X-Board-Unread` count from the response to request number
   * `request`: taken unless an event was applied after that request was sent
   * (then the count may predate it, and a confirmation is due anyway).
   */
  unreadFromHeader(count: number, request: number): void {
    if (this.disposed || this.loading || request <= this.eventMark) return;
    this.store.setUnread(count);
  }

  /** Reads the next page: unread messages first, then every message, newest first. */
  async loadMore(): Promise<void> {
    if (this.options.compareBoards && this.pageError && !this.store.cursor) return this.load().catch(() => undefined);
    if (this.disposed || this.paging || this.loading || this.phase === "done") return;
    const epoch = this.epoch;
    const phase = this.phase;
    this.paging = true;
    this.pageError = false;
    this.store.changed();
    try {
      const page = await this.call("list_inbox", {
        ...(phase === "unread" ? { unread_only: true } : {}),
        limit: this.pageSize,
        ...(this.next ? { after: this.next } : {}),
      });
      if (epoch !== this.epoch) return;
      if (cursorStoreId(page.cursor) !== this.store.storeId) {
        void this.load().catch(() => undefined);
        return;
      }
      this.store.applyPage(page.items);
      if (page.next) {
        this.next = page.next;
      } else {
        this.next = undefined;
        this.phase = phase === "unread" ? "all" : "done";
      }
    } catch {
      if (epoch === this.epoch) this.pageError = true;
    } finally {
      if (epoch === this.epoch) {
        this.paging = false;
        this.store.changed();
      }
    }
    // The unread pages just ran out: go on with the newest read ones.
    if (epoch === this.epoch && phase === "unread" && this.phase === "all") void this.loadMore();
  }

  /** The full message, once `open` has read it. */
  message(id: MessageId): Message | undefined {
    if (!this.store.isRemoved(id)) return this.bodies.get(id);
  }

  /** Opens a message: `read_messages` returns it whole and marks it read. */
  async open(id: MessageId): Promise<Message | undefined> {
    if (this.disposed) return undefined;
    const accessEpoch = this.accessEpoch;
    const result = await this.call("read_messages", { ids: [id] }).catch((error: unknown) => {
      if (accessEpoch === this.accessEpoch && isMissingOrDenied(error) && this.bodies.delete(id)) this.store.changed();
      throw error;
    });
    if (this.disposed || accessEpoch !== this.accessEpoch) return undefined;
    const message = result.messages.find((m) => m.id === id);
    if (message && !this.store.isRemoved(id)) this.bodies.set(id, message);
    else this.bodies.delete(id);
    // `inbox_cursor` is present only when the read changed something: an
    // already read message is not counted down again.
    if (result.inbox_cursor !== undefined) {
      const newly = result.messages.filter((m) => !this.store.isRead(m.id)).map((m) => m.id);
      this.store.markRead(newly, message?.read_at ?? this.now());
    }
    this.store.changed();
    return message;
  }

  /** "Mark all read": `mark_read { all: true }`. */
  async markAllRead(): Promise<void> {
    if (this.disposed) return;
    const epoch = this.epoch;
    const result = await this.call("mark_read", { all: true });
    if (epoch !== this.epoch) return;
    this.store.markRead(result.ids, this.now());
  }

  call<M extends InboxMethod>(method: M, params: ParamsOf<M>, signal = this.signal): Promise<ResultOf<M>> {
    this.ownSent += 1;
    return this.rpc(method, params, signal);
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

function isMissingOrDenied(error: unknown): boolean {
  return isApiError(error) && (error.code === "forbidden" || error.code === "not_found" || error.code === "unauthorized");
}
