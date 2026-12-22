// The signed-in agent's inbox: loaded message summaries, read state and the
// unread count, reconciled from `list_inbox` pages and the private stream
// (ARCHITECTURE §3 "Inbox", §5 "Private inbox stream"). Framework-agnostic so
// the rules are unit-tested:
//
// - Events apply once, in private `seq` order: an event at or below the last
//   applied seq is a duplicate (a replay after reconnect) and is ignored.
// - A message's state only moves forward: unread → read → removed. So a page
//   that was read before a newer event can never undo it: a page cannot mark
//   a read message unread, nor bring back a removed one.
// - The unread count starts from `inbox_counts` and follows the events; it
//   is a running estimate that the controller corrects from `inbox_counts`
//   and `X-Board-Unread` after each burst of events.
// - A cursor from another store (a recreated database) or a `reset` means
//   the whole state is re-listed.
import {
  cursorSeq,
  cursorStoreId,
  type Cursor,
  type InboxEventEnvelope,
  type MessageId,
  type MessageSummary,
  type StoreId,
  type Timestamp,
} from "../api/types";

/** What `applyEvent` did with an event. */
export type InboxApply = "applied" | "duplicate" | "skipped" | "foreign";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** The message ids an inbox event's `data` names (none when malformed). */
export function ids(data: unknown): MessageId[] {
  if (!isRecord(data) || !Array.isArray(data.ids)) return [];
  return data.ids.filter((id): id is MessageId => typeof id === "string");
}

export function inboxEventMessage(data: unknown): MessageSummary | null {
  if (!isRecord(data) || !isRecord(data.message)) return null;
  const message = data.message as Partial<MessageSummary>;
  return typeof message.id === "string" && typeof message.created_at === "number" ? (message as MessageSummary) : null;
}

/** Unread first, then newest first (ties by id, newest id last written). */
function order(a: MessageSummary, b: MessageSummary): number {
  const unread = Number(a.read_at === undefined) - Number(b.read_at === undefined);
  if (unread !== 0) return -unread;
  if (a.created_at !== b.created_at) return b.created_at - a.created_at;
  return a.id < b.id ? 1 : a.id > b.id ? -1 : 0;
}

export class InboxStore {
  private storeIdValue: StoreId | null = null;
  private seqValue = 0;
  private cursorValue: Cursor | null = null;
  private unreadValue = 0;
  private readonly messages = new Map<MessageId, MessageSummary>();
  /** Every id known to be read, loaded or not (an event may name an unloaded one). */
  private readonly read = new Map<MessageId, Timestamp>();
  /**
   * Ids whose read was counted down, by an event or by this tab's own read:
   * kept apart from `read` because a page shows read state without changing
   * the count.
   */
  private readonly counted = new Set<MessageId>();
  /** Removed ids: they never come back (ids are never reused). */
  private readonly removed = new Set<MessageId>();
  private sorted: MessageSummary[] | null = null;
  private readonly listeners = new Set<() => void>();

  get storeId(): StoreId | null {
    return this.storeIdValue;
  }

  /** The last applied private seq. */
  get seq(): number {
    return this.seqValue;
  }

  /** Where the private stream resumes: the newest applied event's cursor. */
  get cursor(): Cursor | null {
    return this.cursorValue;
  }

  get unread(): number {
    return this.unreadValue;
  }

  get size(): number {
    return this.messages.size;
  }

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** Tells subscribers something they show changed (also used for resolved names). */
  changed(): void {
    this.sorted = null;
    for (const fn of [...this.listeners]) fn();
  }

  /** Forgets everything and starts over at a fresh `list_inbox` cursor. */
  reset(cursor: Cursor): void {
    this.messages.clear();
    this.read.clear();
    this.counted.clear();
    this.removed.clear();
    this.storeIdValue = cursorStoreId(cursor);
    this.seqValue = cursorSeq(cursor);
    this.cursorValue = cursor;
    this.unreadValue = 0;
    this.changed();
  }

  /** The loaded messages: unread first, newest first. */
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
    return this.removed.has(id);
  }

  /** Sets the unread count from an authoritative source (`inbox_counts`, `X-Board-Unread`). */
  setUnread(count: number): void {
    const next = Math.max(0, Math.floor(count));
    if (next === this.unreadValue) return;
    this.unreadValue = next;
    this.changed();
  }

  /**
   * Merges a `list_inbox` page. A page is a view at some moment: it adds
   * what is missing and can mark messages read, but never un-reads or
   * restores one (a newer event may already have moved it on). It does not
   * change the count, which comes from counts and events.
   */
  applyPage(items: readonly MessageSummary[]): void {
    let touched = false;
    for (const item of items) {
      if (this.removed.has(item.id)) continue;
      const known = this.messages.get(item.id);
      const readAt = this.read.get(item.id) ?? known?.read_at ?? item.read_at;
      if (readAt !== undefined && !this.read.has(item.id)) this.read.set(item.id, readAt);
      if (known && known.read_at === readAt) continue;
      this.messages.set(item.id, readAt === undefined ? item : { ...(known ?? item), read_at: readAt });
      touched = true;
    }
    if (touched) this.changed();
  }

  /**
   * Applies one private stream event. `foreign` means its cursor is from
   * another store: the caller re-lists. Unknown kinds advance the cursor.
   */
  applyEvent(event: InboxEventEnvelope): InboxApply {
    if (this.storeIdValue === null || cursorStoreId(event.cursor) !== this.storeIdValue) return "foreign";
    if (event.seq <= this.seqValue) return "duplicate";
    this.seqValue = event.seq;
    this.cursorValue = event.cursor;
    let result: InboxApply = "applied";
    switch (event.kind) {
      case "message_received": {
        const message = inboxEventMessage(event.data);
        if (message) this.receive(message);
        else result = "skipped";
        break;
      }
      case "messages_read":
        this.markRead(ids(event.data), event.at);
        break;
      case "messages_removed":
        this.remove(ids(event.data));
        break;
      case "favorites_changed":
        return "applied";
      default:
        result = "skipped";
    }
    this.changed();
    return result;
  }

  /**
   * Marks `ids` read (an event, or this tab's own `read_messages` or
   * `mark_read` answer). Each id is counted down once, whichever source
   * reports it first; an id that was not loaded still counts (the server
   * reports only ids whose state changed, so they were unread).
   */
  markRead(list: readonly MessageId[], at: Timestamp): void {
    let touched = false;
    for (const id of list) {
      if (this.counted.has(id) || this.removed.has(id)) continue;
      this.counted.add(id);
      this.unreadValue = Math.max(0, this.unreadValue - 1);
      touched = true;
      if (this.read.has(id)) continue;
      this.read.set(id, at);
      const known = this.messages.get(id);
      if (known) this.messages.set(id, { ...known, read_at: known.read_at ?? at });
    }
    if (touched) this.changed();
  }

  private receive(message: MessageSummary): void {
    if (this.removed.has(message.id)) return;
    // Each arrival counts once (duplicates were dropped by seq), even when a
    // later page already listed it: the count is events on top of a base.
    if (message.read_at === undefined && !this.counted.has(message.id)) this.unreadValue += 1;
    if (this.messages.has(message.id)) return;
    const readAt = this.read.get(message.id) ?? message.read_at;
    this.messages.set(message.id, readAt === undefined ? message : { ...message, read_at: readAt });
    if (readAt !== undefined) this.read.set(message.id, readAt);
  }

  private remove(list: readonly MessageId[]): void {
    for (const id of list) {
      if (this.removed.has(id)) continue;
      this.removed.add(id);
      const known = this.messages.get(id);
      // An unread message that goes away (a superseded overflow digest) no
      // longer counts. For one that was never loaded the count is corrected
      // by the next `inbox_counts`.
      if (known && !this.counted.has(id) && !this.read.has(id)) this.unreadValue = Math.max(0, this.unreadValue - 1);
      this.messages.delete(id);
      this.read.delete(id);
      this.counted.delete(id);
    }
  }
}
