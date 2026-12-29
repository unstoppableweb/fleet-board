// Signed-in agent inbox cursor, read count tracking, and unread count from
// the private stream. Message summaries, sorting, paging, and cached bodies
// live in `inboxList.ts` inside the lazy inbox panel chunk.
import {
  cursorSeq,
  cursorStoreId,
  type Cursor,
  type InboxEventEnvelope,
  type MessageId,
  type MessageSummary,
  type StoreId,
} from "../api/types";

/** What `applyEvent` did with an event. */
export type InboxApply = "applied" | "duplicate" | "skipped" | "foreign";

export interface InboxStoreSink {
  onReset(cursor: Cursor): void;
  onEvent(event: InboxEventEnvelope): void;
}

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

export class InboxStore {
  private storeIdValue: StoreId | null = null;
  private seqValue = 0;
  private cursorValue: Cursor | null = null;
  private unreadValue = 0;
  /** Ids counted down from the unread count by an event or local read. */
  private readonly counted = new Set<MessageId>();
  /** Removed ids never come back. */
  private readonly removed = new Set<MessageId>();
  /** Unread message ids tracked for removal count updates. */
  private readonly unreadIds = new Set<MessageId>();
  private readonly listeners = new Set<() => void>();
  private sink: InboxStoreSink | null = null;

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

  attach(sink: InboxStoreSink | null): void {
    this.sink = sink;
  }

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** Tells subscribers something they show changed (also used for resolved names). */
  changed(): void {
    for (const fn of [...this.listeners]) fn();
  }

  /** Forgets everything and starts over at a fresh `list_inbox` cursor. */
  reset(cursor: Cursor): void {
    this.counted.clear();
    this.removed.clear();
    this.unreadIds.clear();
    this.storeIdValue = cursorStoreId(cursor);
    this.seqValue = cursorSeq(cursor);
    this.cursorValue = cursor;
    this.unreadValue = 0;
    this.sink?.onReset(cursor);
    this.changed();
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

  /** Tracks whether a paged message id is unread for removal count updates. */
  trackUnread(id: MessageId, unread: boolean): void {
    if (unread && !this.counted.has(id) && !this.removed.has(id)) this.unreadIds.add(id);
    else this.unreadIds.delete(id);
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
        this.markRead(ids(event.data), false);
        break;
      case "messages_removed":
        this.remove(event.data);
        break;
      case "favorites_changed":
        return "applied";
      default:
        result = "skipped";
    }
    if (result === "applied") this.sink?.onEvent(event);
    this.changed();
    return result;
  }

  /** Counts each newly read id down once from the unread count. */
  markRead(list: readonly MessageId[], notify = true): boolean {
    let touched = false;
    for (const id of list) {
      if (this.counted.has(id) || this.removed.has(id)) continue;
      this.counted.add(id);
      this.unreadIds.delete(id);
      this.unreadValue = Math.max(0, this.unreadValue - 1);
      touched = true;
    }
    if (touched && notify) this.changed();
    return touched;
  }

  private receive(message: MessageSummary): void {
    if (this.removed.has(message.id)) return;
    if (message.read_at === undefined && !this.counted.has(message.id)) {
      this.unreadValue += 1;
      this.unreadIds.add(message.id);
    }
  }

  private remove(data: unknown): void {
    const superseded = isRecord(data) && data.reason === "superseded";
    for (const id of ids(data)) {
      if (this.removed.has(id)) continue;
      this.removed.add(id);
      const knownUnread = this.unreadIds.delete(id);
      if ((knownUnread || superseded) && !this.counted.has(id)) {
        this.unreadValue = Math.max(0, this.unreadValue - 1);
      }
      this.counted.delete(id);
    }
  }
}
