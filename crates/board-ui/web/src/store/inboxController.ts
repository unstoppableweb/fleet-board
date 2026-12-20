// Drives an InboxStore: the first `list_inbox` page and `inbox_counts`, the
// private stream's events, paging (unread messages first, then the rest),
// reads, "mark all read", count corrections and the names of senders and
// referenced items. Framework-agnostic and unit-tested.
import { isApiError } from "../api/client";
import {
  cursorStoreId,
  kindOfId,
  type Cursor,
  type InboxEventEnvelope,
  type ItemDetail,
  type Message,
  type MessageId,
  type MessageRef,
  type MethodName,
  type ParamsOf,
  type ResultOf,
  type Rpc,
} from "../api/types";
import { boardHash, itemHash } from "../route";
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
}

/** The board link of a message's `ref`. */
export interface RefLink {
  href: string;
  label: string;
  title?: string;
}

type Phase = "unread" | "all" | "done";

const RELOAD_BACKOFF_MS = 1_000;
const MAX_BACKOFF_MS = 30_000;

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
  private phase: Phase = "unread";
  private next: string | undefined;
  private paging = false;
  private pageError = false;
  private loading = false;
  private reloadFailures = 0;
  private reloadTimer: unknown = null;
  private confirmTimer: unknown = null;
  /** `sent()` when the last event was applied: a count from a request sent before it is stale. */
  private eventMark = 0;
  private readonly bodies = new Map<MessageId, Message>();
  /** Sender id → name; null when the lookup failed. */
  private readonly names = new Map<string, string | null>();
  /** Requests sent by this controller, the request clock when no `sent` is given. */
  private ownSent = 0;
  private readonly reloadListeners = new Set<(cursor: Cursor) => void>();

  constructor(private readonly rpc: Rpc, options: InboxOptions = {}) {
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
    this.loading = true;
    // A page in flight belongs to the old epoch, and its `finally` leaves
    // `paging` alone; the new epoch starts with no page loading.
    this.paging = false;
    if (this.reloadTimer !== null) {
      this.clearTimer(this.reloadTimer);
      this.reloadTimer = null;
    }
    try {
      const page = await this.call("list_inbox", { unread_only: true, limit: this.pageSize });
      if (epoch !== this.epoch) return;
      // Message bodies never change, so the cache survives a reset: an open
      // message keeps showing instead of waiting for a re-read. Removed
      // messages leave it through their `messages_removed` events.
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
      if (hasCode(error, "unauthorized")) throw error;
      this.reloadFailures += 1;
      const delay = Math.min(MAX_BACKOFF_MS, RELOAD_BACKOFF_MS * 2 ** (this.reloadFailures - 1));
      this.reloadTimer = this.setTimer(() => {
        this.reloadTimer = null;
        void this.load().catch(() => undefined);
      }, delay);
    }
  }

  /** Applies one private stream event; an event from another store re-lists. */
  applyEvent(event: InboxEventEnvelope): void {
    if (this.disposed) return;
    const storeId = this.store.storeId;
    const currentStore = storeId === cursorStoreId(event.cursor);
    if (currentStore && event.seq > this.store.seq && event.kind === "message_received" &&
        inboxEventMessage(event.data)?.topic === "member_removed") {
      // An item can have moved since its message was recorded.
      this.accessGeneration += 1;
      this.bodies.clear();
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
    if (this.store.applyEvent(event) === "duplicate") return;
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
    const epoch = this.epoch;
    const accessEpoch = this.accessEpoch;
    const result = await this.call("read_messages", { ids: [id] }).catch((error: unknown) => {
      if (accessEpoch === this.accessEpoch && isMissingOrDenied(error) && this.bodies.delete(id)) this.store.changed();
      throw error;
    });
    if (this.disposed || accessEpoch !== this.accessEpoch) return undefined;
    // A body never changes, so it is kept even when a reset started while the
    // read was in flight (the open message would otherwise wait forever). Only
    // the unread accounting belongs to the epoch; the reset re-reads the count.
    const message = result.messages.find((m) => m.id === id);
    if (message && !this.store.isRemoved(id)) this.bodies.set(id, message);
    else this.bodies.delete(id);
    if (epoch !== this.epoch) {
      this.store.changed();
      return message;
    }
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

  /**
   * A sender's `@name`, `system` for notifications, or undefined while the
   * name is looked up (once per sender; a failed lookup shows the id).
   */
  senderName(sender: string): string | undefined {
    if (sender === "system") return "system";
    const known = this.names.get(sender);
    if (known !== undefined) return known === null ? sender : `@${known}`;
    if (!this.lookups.has(sender) && !this.disposed) this.lookUp(sender);
    return undefined;
  }

  private readonly lookups = new Set<string>();

  private lookUp(sender: string): void {
    this.lookups.add(sender);
    this.call("get_agent", { agent: sender }).then(
      (result) => {
        if (this.disposed) return;
        this.names.set(sender, result.agent.name);
        this.store.changed();
      },
      () => {
        if (this.disposed) return;
        this.names.set(sender, null);
        this.store.changed();
      },
    );
  }

  /** Resolve a message link and its current item title for this open. */
  async refLink(ref: MessageRef | undefined, signal?: AbortSignal): Promise<RefLink | null> {
    const startEpoch = this.accessEpoch;
    const request = signal && typeof AbortSignal.any === "function"
      ? AbortSignal.any([signal, this.abort.signal])
      : signal ?? this.abort.signal;
    if (this.disposed || request.aborted) return null;
    const item = ref?.item;
    const kind = (item && kindOfId(item)) || "task";
    // The item is read by its stable id and linked on the board it is on now:
    // a task moved since the message (phase 17) is on another board, with
    // that board's number, so the message's board never names it.
    let found: ItemDetail | undefined;
    if (item) {
      try {
        found = (await this.call("get_item", { item }, request)).item;
      } catch {
        // The item is gone: the message's board is still worth a link.
      }
    }
    const home = found?.board_id ?? ref?.board;
    if (!home || request.aborted || this.disposed || startEpoch !== this.accessEpoch) return null;
    let slug = home;
    let title: string | undefined;
    try {
      slug = (await this.call("get_board", { board: home }, request)).board.slug;
      title = found?.title;
    } catch {
      // Keep the link by board ID when the board lookup fails.
    }
    // The item's detail panel, over its board's view of its kind.
    if (request.aborted || this.disposed || startEpoch !== this.accessEpoch) return null;
    if (found) return { href: itemHash(slug, kind, found.number), label: `${slug}#${found.number}`, title };
    return { href: boardHash(slug, kind), label: slug };
  }

  private call<M extends MethodName>(method: M, params: ParamsOf<M>, signal = this.abort.signal): Promise<ResultOf<M>> {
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

function hasCode(error: unknown, code: string): boolean {
  return typeof error === "object" && error !== null && (error as { code?: unknown }).code === code;
}

function isMissingOrDenied(error: unknown): boolean {
  return isApiError(error) && (error.code === "forbidden" || error.code === "not_found" || error.code === "unauthorized");
}
