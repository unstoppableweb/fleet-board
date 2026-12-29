// Message list, sort, paging, and cached bodies for the lazy inbox panel.
// Attaches to the session's InboxController on first open.
import {
  cursorStoreId,
  type InboxEventEnvelope,
  type Message,
  type MessageId,
  type MessageSummary,
  type ResultOf,
  type Timestamp,
} from "../api/types";
import { ids, inboxEventMessage } from "./inbox";
import type { InboxController } from "./inboxController";

type Phase = "unread" | "all" | "done";

/** Unread first, then newest first (ties by id, newest id last written). */
function order(a: MessageSummary, b: MessageSummary): number {
  const unread = Number(a.read_at === undefined) - Number(b.read_at === undefined);
  if (unread !== 0) return -unread;
  if (a.created_at !== b.created_at) return b.created_at - a.created_at;
  return a.id < b.id ? 1 : a.id > b.id ? -1 : 0;
}

export class InboxList {
  private readonly messages = new Map<MessageId, MessageSummary>();
  private readonly read = new Map<MessageId, Timestamp>();
  readonly bodies = new Map<MessageId, Message>();
  private sorted: MessageSummary[] | null = null;
  private phase: Phase = "unread";
  private next: string | undefined;
  private paging = false;
  private pageError = false;
  private loaded = false;
  private allStarted = false;
  private active = false;

  constructor(private readonly controller: InboxController, private readonly pageSize = 50) {
    controller.attach({
      onEvent: (event) => this.applyEvent(event),
      onReset: () => this.reset(),
      onLoadStart: () => {
        this.paging = false;
        this.pageError = false;
      },
      onAccessInvalidated: () => this.bodies.clear(),
      activePageSize: () => (this.active ? this.pageSize : 1),
      onInitialPage: (page) => this.applyInitialPage(page),
    });
    controller.onReloaded(() => {
      if (this.active && (!this.loaded || (this.phase === "all" && !this.allStarted))) {
        void this.loadMore();
      }
    });
  }

  get size(): number {
    return this.messages.size;
  }

  get hasMore(): boolean {
    return this.phase !== "done" || this.controller.loadFailed;
  }

  get isPaging(): boolean {
    return this.paging || this.controller.isLoading;
  }

  get pageFailed(): boolean {
    return this.pageError || this.controller.loadFailed;
  }

  list(): readonly MessageSummary[] {
    this.sorted ??= [...this.messages.values()].sort(order);
    return this.sorted;
  }

  get(id: MessageId): MessageSummary | undefined {
    return this.messages.get(id);
  }

  isRead(id: MessageId): boolean {
    return this.read.has(id);
  }

  isRemoved(id: MessageId): boolean {
    return this.controller.store.isRemoved(id);
  }

  activate(): void {
    this.active = true;
    if (!this.paging && !this.controller.isLoading && this.controller.store.cursor !== null && (!this.loaded || (this.phase === "all" && !this.allStarted))) {
      void this.loadMore();
    }
  }

  deactivate(): void {
    this.active = false;
  }

  /** Merges a `list_inbox` page without undoing newer read or removal events. */
  applyPage(items: readonly MessageSummary[]): void {
    let touched = false;
    for (const item of items) {
      if (this.isRemoved(item.id)) continue;
      const known = this.messages.get(item.id);
      const readAt = this.read.get(item.id) ?? known?.read_at ?? item.read_at;
      if (readAt !== undefined && !this.read.has(item.id)) this.read.set(item.id, readAt);
      this.controller.store.trackUnread(item.id, readAt === undefined);
      if (known && known.read_at === readAt) continue;
      this.messages.set(item.id, readAt === undefined ? item : { ...(known ?? item), read_at: readAt });
      touched = true;
    }
    if (touched) {
      this.sorted = null;
      this.controller.store.changed();
    }
  }

  /** Marks `list` read in the panel and decrements each unread id once. */
  markRead(list: readonly MessageId[], at: Timestamp): void {
    let touched = false;
    for (const id of list) {
      if (this.isRemoved(id) || this.read.has(id)) continue;
      this.read.set(id, at);
      const known = this.messages.get(id);
      if (known) this.messages.set(id, { ...known, read_at: known.read_at ?? at });
      touched = true;
    }
    if (touched) this.sorted = null;
    const counted = this.controller.store.markRead(list);
    if (touched && !counted) this.controller.store.changed();
  }

  /** Reads the next page: unread messages first, then every message, newest first. */
  async loadMore(): Promise<void> {
    if (this.controller.loadFailed) return this.controller.load().catch(() => undefined);
    if (this.controller.isDisposed || this.paging || this.controller.isLoading || this.controller.store.cursor === null || this.phase === "done") return;
    const epoch = this.controller.snapshotEpoch;
    const phase = this.phase;
    this.paging = true;
    this.pageError = false;
    this.controller.store.changed();
    let continueToAll = false;
    try {
      const page = await this.controller.call("list_inbox", {
        ...(phase === "unread" ? { unread_only: true } : {}),
        limit: this.pageSize,
        ...(this.next ? { after: this.next } : {}),
      });
      if (epoch !== this.controller.snapshotEpoch) return;
      if (cursorStoreId(page.cursor) !== this.controller.store.storeId) {
        void this.controller.load().catch(() => undefined);
        return;
      }
      this.loaded = true;
      if (phase === "all") this.allStarted = true;
      this.applyPage(page.items);
      if (page.next) {
        this.next = page.next;
      } else {
        this.next = undefined;
        this.phase = phase === "unread" ? "all" : "done";
        continueToAll = phase === "unread";
      }
    } catch {
      if (epoch === this.controller.snapshotEpoch) this.pageError = true;
    } finally {
      if (epoch === this.controller.snapshotEpoch) {
        this.paging = false;
        if (continueToAll) void this.loadMore();
        else this.controller.store.changed();
      }
    }
  }

  private applyInitialPage(page: ResultOf<"list_inbox">): void {
    this.loaded = true;
    this.allStarted = false;
    this.next = page.next;
    this.phase = page.next ? "unread" : "all";
    this.applyPage(page.items);
  }

  private reset(): void {
    this.messages.clear();
    this.read.clear();
    this.sorted = null;
    this.phase = "unread";
    this.next = undefined;
    this.paging = false;
    this.pageError = false;
    this.loaded = false;
    this.allStarted = false;
  }

  private applyEvent(event: InboxEventEnvelope): void {
    switch (event.kind) {
      case "message_received": {
        const message = inboxEventMessage(event.data);
        if (!message || this.isRemoved(message.id) || this.messages.has(message.id)) return;
        const readAt = this.read.get(message.id) ?? message.read_at;
        this.messages.set(message.id, readAt === undefined ? message : { ...message, read_at: readAt });
        if (readAt !== undefined) this.read.set(message.id, readAt);
        this.sorted = null;
        break;
      }
      case "messages_read": {
        for (const id of ids(event.data)) {
          if (this.isRemoved(id) || this.read.has(id)) continue;
          this.read.set(id, event.at);
          const known = this.messages.get(id);
          if (known) {
            this.messages.set(id, { ...known, read_at: known.read_at ?? event.at });
            this.sorted = null;
          }
        }
        break;
      }
      case "messages_removed": {
        for (const id of ids(event.data)) {
          this.bodies.delete(id);
          this.read.delete(id);
          if (this.messages.delete(id)) this.sorted = null;
        }
        break;
      }
    }
  }
}

const lists = new WeakMap<InboxController, InboxList>();

export function inboxList(controller: InboxController, pageSize = 50): InboxList {
  let list = lists.get(controller);
  if (!list) {
    list = new InboxList(controller, pageSize);
    lists.set(controller, list);
  }
  return list;
}
