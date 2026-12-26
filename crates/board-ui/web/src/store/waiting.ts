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
import { recipientIds, type BoardSummary, type EventEnvelope, type InboxEventEnvelope, type ItemCard, type Rpc } from "../api/types";
import type { ApiClient } from "../api/client";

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
  private readonly slugs = new Map<string, Pick<BoardSummary, "id" | "slug" | "name" | "icon" | "color"> | undefined>();
  private abort = new AbortController();

  constructor(
    /** Also the lazily loaded list's (its answer form's `answer_wait` and `@` autocomplete). */
    readonly rpc: Rpc,
    /** The signed-in agent's id; the list keeps its open forms and drafts per agent. */
    readonly self: string,
    private readonly changed: () => void,
    private readonly read: Pick<ApiClient, "waitingItems" | "waitingBoardDetails">,
  ) {}

  dispose(): void {
    this.disposed = true;
    this.abort.abort();
  }

  reset(): void {
    this.abort.abort();
    this.abort = new AbortController();
    this.refresh = "idle";
    this.items = [];
    this.more = this.loaded = false;
    this.error = null;
    this.slugs.clear();
    this.notify();
  }

  details(board: string) { return this.slugs.get(board); }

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
      const page = await this.read.waitingItems(this.self, WAITING_PAGE, signal);
      if (signal.aborted) return;
      this.items = page.items;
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

  /**
   * A private inbox stream event: a `waiting_on` notice means a wait on this
   * agent changed; an `overflow` digest may have folded one in at the unread
   * limit, so it reads again too.
   */
  applyInboxEvent(event: InboxEventEnvelope): void {
    const topic = (event.data as { message?: { topic?: string } } | null)?.message?.topic;
    if (event.kind === "message_received" && (topic === "waiting_on" || topic === "overflow")) void this.load();
  }

  /** An open board's event: read again when it changes a wait on this agent or touches a listed item. */
  applyBoardEvent(event: EventEnvelope): void {
    const data = event.data as { item_id?: string; item?: ItemCard; fields?: string[] } | null;
    if (event.kind === "item_deleted") {
      if (data?.item_id && this.listed(data.item_id)) void this.load();
      return;
    }
    if (event.kind !== "item_updated" || !event.item || !Array.isArray(data?.fields)) return;
    const { fields, item } = data;
    if (fields.includes("waiting_on") ? this.listed(event.item) || recipientIds(item).includes(this.self) : fields.includes("title") && this.listed(event.item)) void this.load();
  }

  private listed(id: string): boolean {
    return this.items.some((item) => item.id === id);
  }

  /** Reads a board's slug once (also the view's, for the items past this page). */
  readSlug(board: string): void {
    if (this.slugs.has(board)) return;
    this.slugs.set(board, undefined);
    const { signal } = this.abort;
    void this.read.waitingBoardDetails(board, signal).then(
      (details) => {
        if (signal.aborted) return;
        this.slugs.set(board, { ...details, id: board });
        this.notify();
      },
      // Unreadable: the row links by board id (the route accepts it).
      () => undefined,
    );
  }

  private notify(): void {
    try { this.changed(); } catch { /* A view callback cannot interrupt the store. */ }
  }
}
