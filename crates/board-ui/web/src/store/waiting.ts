// The "Waiting on you" view's state (manifest feature `item.waiting`): the
// items waiting on the signed-in agent across every board it can see,
// `find_items { waiting_on }` (one page; "N+" past it). Framework-agnostic.
//
// It reads again (one read at a time; anything arriving meanwhile is one
// read after it) when:
// - a `waiting_on` notice arrives on the private inbox stream (asked, or a
//   wait on the agent cleared or re-asked of someone else by another);
// - the inbox reloads its snapshot after the first time (a stream reset or
//   an expired cursor: notices in the gap are never replayed);
// - its panel opens (defence in depth against a notice that never came);
// - an open board's event changes a wait on the agent, or touches an item
//   in the list (cleared, re-asked of someone else, renamed, deleted).
// Who asked is on the card (`waiting_by`), so the view reads nothing else.
import type { EventEnvelope, InboxEventEnvelope, ItemCard, Rpc } from "../api/types";

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

export const WAITING_PAGE = 50;

/** The header's count: "" for none, "N", or "N+" when more than a page waits. */
export function countText(feed: { items: readonly unknown[]; more: boolean }): string {
  if (feed.items.length === 0) return "";
  return feed.more ? `${feed.items.length}+` : String(feed.items.length);
}

/** Who asked the item's current question (`waiting_by`'s name); null when the card does not say. */
export function askedBy(item: ItemCard): string | null {
  return item.waiting_by?.name ?? null;
}

/** What the feed needs from the session's inbox (`InboxUi`): its stream events and its snapshot reloads. */
export interface InboxSource {
  onEvent(fn: (event: InboxEventEnvelope) => void): () => void;
  onReloaded(fn: () => void): () => void;
}

/**
 * Keeps the feed current from the inbox: `waiting_on` (and `overflow`)
 * notices, and every successful snapshot reload. A snapshot's notices are
 * never replayed as stream events, and the first one may land after the
 * feed's own first read (after a failed first attempt, say), so each one
 * reads again; reads coalesce, so the session's start costs at most one
 * extra read. Returns the unsubscribe.
 */
export function connectInbox(feed: WaitingFeed, inbox: InboxSource): () => void {
  const offEvent = inbox.onEvent((event) => feed.applyInboxEvent(event));
  const offReload = inbox.onReloaded(() => {
    void feed.load();
  });
  return () => {
    offEvent();
    offReload();
  };
}

export class WaitingFeed {
  items: ItemCard[] = [];
  /** More items wait than the page shows. */
  more = false;
  loaded = false;
  started = 0;
  gen = 0;
  error: unknown = null;
  private refresh: "idle" | "running" | "again" = "idle";
  private disposed = false;
  private readonly slugs = new Map<string, { slug: string; name: string }>();
  private readonly slugReads = new Map<string, Promise<void>>();
  private readonly listeners = new Set<() => void>();
  private abort = new AbortController();
  forgetBoard?: (board: string) => void;

  constructor(
    /** Also the lazily loaded list's (its answer form's `answer_wait` and `@` autocomplete). */
    readonly rpc: Rpc,
    /** The signed-in agent's id; the list keeps its open forms and drafts per agent. */
    readonly self: string,
  ) {}

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  dispose(): void {
    this.disposed = true;
    this.abort.abort();
  }

  reset(board?: string): void {
    this.abort.abort();
    this.abort = new AbortController();
    this.refresh = "idle";
    this.items = [];
    this.more = this.loaded = false;
    this.error = null;
    this.slugs.clear();
    this.slugReads.clear();
    if (board) this.forgetBoard?.(board);
    this.notify();
  }

  /** A board's slug, once read (the link to the item's panel needs it). */
  slug(board: string, field: "slug" | "name" = "slug"): string | undefined {
    return this.slugs.get(board)?.[field];
  }

  /** Reads the list (again). One read at a time: calls meanwhile are one read after it. */
  async load(): Promise<void> {
    if (this.disposed) return;
    if (this.refresh !== "idle") {
      this.refresh = "again";
      return;
    }
    this.refresh = "running";
    const mine = ++this.started;
    const { signal } = this.abort;
    try {
      const page = await this.rpc("find_items", { waiting_on: this.self, limit: WAITING_PAGE }, signal);
      if (signal.aborted) return;
      // Newest question first.
      this.items = [...page.items].sort((a, b) => (b.waiting_since ?? 0) - (a.waiting_since ?? 0));
      this.more = page.next !== undefined;
      this.loaded = true;
      this.gen = mine;
      this.error = null;
      for (const item of this.items) this.readSlug(item.board_id);
    } catch (error) {
      if (!signal.aborted) this.error = error;
    } finally {
      if (!signal.aborted) {
        // Set by calls made while this read was in flight (TypeScript cannot see across the await).
        const again = (this.refresh as WaitingFeed["refresh"]) === "again";
        this.refresh = "idle";
        this.notify();
        if (again) void this.load();
      }
    }
  }

  /** The panel opened: read again (coalesced with a read in flight). */
  panelOpened(): void {
    void this.load();
  }

  /**
   * A private inbox stream event: a `waiting_on` notice means a wait on this
   * agent changed; an `overflow` digest may have folded one in at the unread
   * limit, so it reads again too.
   */
  applyInboxEvent(event: InboxEventEnvelope): void {
    if (event.kind !== "message_received" || !isObject(event.data) || !isObject(event.data.message)) return;
    const topic = event.data.message.topic;
    if (topic === "waiting_on" || topic === "overflow") void this.load();
  }

  /** An open board's event: read again when it changes a wait on this agent or touches a listed item. */
  applyBoardEvent(event: EventEnvelope): void {
    const data = isObject(event.data) ? event.data : {};
    if (event.kind === "item_deleted") {
      if (typeof data.item_id === "string" && this.listed(data.item_id)) void this.load();
      return;
    }
    if (event.kind !== "item_updated" || event.item === undefined) return;
    const fields = Array.isArray(data.fields) ? data.fields : [];
    const card = isObject(data.item) ? data.item : {};
    const waitingOnMe = isObject(card.waiting_on) && card.waiting_on.id === this.self;
    if ((fields.includes("waiting_on") && (waitingOnMe || this.listed(event.item))) || (fields.includes("title") && this.listed(event.item))) void this.load();
  }

  private listed(id: string): boolean {
    return this.items.some((item) => item.id === id);
  }

  /** Reads a board's slug once (also the view's, for the items past this page). */
  readSlug(board: string): void {
    if (this.slugs.has(board) || this.slugReads.has(board)) return;
    const { signal } = this.abort;
    const read = this.rpc("get_board", { board }, signal).then(
      (info) => {
        if (signal.aborted) return;
        this.slugs.set(board, info.board);
        this.notify();
      },
      // Unreadable: the row links by board id (the route accepts it).
      () => undefined,
    );
    this.slugReads.set(board, read);
  }

  private notify(): void {
    for (const fn of this.listeners) {
      try { fn(); } catch { /* A view callback cannot interrupt the store. */ }
    }
  }
}
