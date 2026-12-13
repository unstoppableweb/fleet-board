// The board activity panel's state: `activity { board, kinds?, limit, after }`
// newest first, keyset-paged with "Older", and kept live from the board
// stream. Framework-agnostic and unit-tested.
//
// Rules:
// - a kind filter change or a reload (after the board view reset) starts a
//   new request epoch: the list empties and the first page is read again;
//   an answer from an older epoch is dropped;
// - live: board events held while the first page is in flight, then every
//   item-scoped event, or board-level one of `BOARD_ACTIVITY` (board
//   settings, membership, roles), after the first page's cursor that the
//   filter admits is prepended once (deduplicated by seq); older pages
//   append;
// - references come from event cards and tombstones by seq, or from a
//   `get_item` lookup when unknown; failed lookups can be retried. A reload
//   forgets references and lookups, including those still in flight.
import { hasLevelChange, hasMentionChange, isSubscriberEcho } from "../history";
import { itemHash } from "../route";
import { redactText } from "../safeLinks";
import { errorCode } from "../api/client";
import { cursorSeq, cursorStoreId, type ActivityKind, type EventEnvelope, type ItemKind, type PageToken, type Rpc } from "../api/types";

export const ACTIVITY_PAGE = 50;
export const PROJECT_ACTIVITY_PAGE = 200;
/** Live events held while the first page loads (more and the page is simply read again). */
export const MAX_HELD = 1000;

export function actorLabel(event: EventEnvelope): string {
  return redactText(event.actor_name || "administrator") + (event.via === "local_admin" ? " (as local admin)" : "");
}

/** The filters the panel offers, with the event kinds each admits live (the daemon's groups). */
export const ACTIVITY_FILTERS: ReadonlyArray<{ kind: ActivityKind; label: string; events: readonly string[]; feature?: string }> = [
  { kind: "handoff", label: "Hand-offs", events: ["item_claimed", "item_released", "owner_changed"] },
  { kind: "status", label: "Status", events: ["item_moved"] },
  // The daemon's `edits` group includes a move to another board (phase 17).
  { kind: "edits", label: "Edits", events: ["item_updated", "board_updated", "item_board_changed"] },
  { kind: "comments", label: "Comments", events: ["comment_added"] },
  { kind: "subscribers", label: "Subscribers", events: ["subscribers_changed", "member_joined", "member_left", "member_role_changed"] },
  // Events carrying a mention change (selected by their `changes`, not by kind); manifest feature `mentions`.
  { kind: "mentions", label: "Mentions", events: [], feature: "mentions" },
  /** Offered only when the daemon has the `attachments` feature (an older one refuses the kind). */
  { kind: "attachments", label: "Files", events: ["attachment_added", "attachment_removed"] },
  // Relation changes, and the moves and releases of a mark (selected by reason); manifest feature `item.relations`.
  { kind: "relations", label: "Relations", events: ["relations_changed"], feature: "item.relations" },
];

/** The board-level kinds (no item) the daemon's board feed carries: its settings, membership and roles. */
export const BOARD_ACTIVITY: ReadonlySet<string> = new Set(["board_updated", "member_joined", "member_left", "member_role_changed"]);

/** Event kinds that are never activity (bookkeeping, owner liveness), even unfiltered. */
const NOT_ACTIVITY = new Set(["item_counters", "owner_activity"]);

export interface ItemInfo {
  number: number;
  title: string;
  kind: ItemKind;
  /**
   * The board the item is on (the card's `board_id`); its number is that
   * board's. A task moved away (phase 17) is on another board than the feed's.
   */
  board?: string;
  /** That board's slug, when an event recorded it (a move's `to`). */
  slug?: string;
  /** The item no longer exists. */
  gone?: boolean;
}

/**
 * The link to an item named in a board's activity: on this board by its address,
 * or, for a task now on another board (moved away), on that board by its id
 * (the route accepts it; the view shows the current slug), named `web#42`.
 */
export function itemLink(info: ItemInfo, boardId: string, slug: string, addressBoard = slug): { href: string; label: string } {
  if (info.board !== undefined && info.board !== boardId) {
    return { href: itemHash(info.board, info.kind, info.number), label: `${info.slug ?? info.board}#${info.number} ${info.title}` };
  }
  return { href: itemHash(addressBoard, info.kind, info.number), label: `#${info.number} ${info.title}` };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** The item an event is about: its envelope's, or a tombstone's `item_id`. */
export function eventItemId(event: EventEnvelope): string | undefined {
  if (event.item !== undefined) return event.item;
  return event.kind === "item_deleted" && isRecord(event.data) && typeof event.data.item_id === "string" ? event.data.item_id : undefined;
}

/** Whether a live event belongs in a feed filtered to `kinds` (empty: every item-scoped kind and `BOARD_ACTIVITY`). */
export function admits(event: EventEnvelope, kinds: readonly ActivityKind[]): boolean {
  if (eventItemId(event) === undefined && !BOARD_ACTIVITY.has(event.kind)) return false;
  if (NOT_ACTIVITY.has(event.kind) || isSubscriberEcho(event)) return false;
  if (kinds.length === 0) return true;
  // The daemon's `subscribers` group also selects level changes (an `item_updated`).
  if (kinds.includes("subscribers") && hasLevelChange(event)) return true;
  if (kinds.includes("mentions") && hasMentionChange(event)) return true;
  if (kinds.includes("relations") && (event.kind === "item_moved" || event.kind === "item_released") && isRecord(event.data) && event.data.reason === "marked_duplicate") return true;
  return ACTIVITY_FILTERS.some((filter) => kinds.includes(filter.kind) && filter.events.includes(event.kind));
}

export class ActivityFeed {
  items: EventEnvelope[] = [];
  next: PageToken | undefined;
  /** Whether the first page of the current epoch is in. */
  loaded = false;
  loading = false;
  error: unknown = null;
  private filter: ActivityKind[] = [];
  private epoch = 0;
  private seqs = new Set<number>();
  /** Live events after this seq are new (the first page's cursor). */
  private mark = -1;
  private storeId: string | null = null;
  private held: EventEnvelope[] = [];
  private heldOverflow = false;
  private disposed = false;
  private readonly infos = new Map<string, ItemInfo & { seq: number }>();
  private readonly lookups = new Map<string, "pending" | "failed">();
  /** Bumped by a reload: a lookup answered for an older generation is dropped. */
  private generation = 0;
  private readonly listeners = new Set<() => void>();
  private readonly abort = new AbortController();

  constructor(
    private readonly rpc: Rpc,
    /** The board's `brd_…` id (or slug). */
    private readonly board: string,
    /** The project whose task activity to read instead of the board's activity. */
    private readonly scope?: { project: string },
    /** Page size for `activity` reads (default: `ACTIVITY_PAGE`). */
    private readonly limit = ACTIVITY_PAGE,
  ) {}

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  get kinds(): readonly ActivityKind[] {
    return this.filter;
  }

  get more(): boolean {
    return this.loaded && this.next !== undefined;
  }

  dispose(): void {
    this.disposed = true;
    this.epoch += 1;
    this.abort.abort();
  }

  /** Changes the kind filter (empty: everything) and reads the first page again. */
  setKinds(kinds: readonly ActivityKind[]): Promise<void> {
    this.filter = ACTIVITY_FILTERS.map((f) => f.kind).filter((kind) => kinds.includes(kind));
    return this.load();
  }

  /**
   * The reload after a board reset: events were missed, so the item names
   * learned so far (titles, numbers, deletions) may be stale. They are
   * forgotten, lookups in flight are disowned, and the first page is read
   * again; names come back from its cards and from new lookups.
   */
  reload(): Promise<void> {
    this.generation += 1;
    this.infos.clear();
    this.lookups.clear();
    this.notify();
    return this.load();
  }

  /** Reads the first page (a new epoch: the list empties): a filter change, a retry, or `reload`. */
  async load(): Promise<void> {
    if (this.disposed) return;
    const epoch = ++this.epoch;
    this.items = [];
    this.seqs.clear();
    this.next = undefined;
    this.loaded = false;
    this.mark = -1;
    this.held = [];
    this.heldOverflow = false;
    await this.page(epoch, undefined);
  }

  /** Reads the next (older) page. */
  async loadMore(): Promise<void> {
    if (this.disposed || this.loading || !this.more) return;
    await this.page(this.epoch, this.next);
  }

  /** Retries the failed request (the first page, or the next one). */
  retry(): Promise<void> {
    return this.more ? this.loadMore() : this.load();
  }

  private async page(epoch: number, after: PageToken | undefined): Promise<void> {
    this.loading = true;
    this.error = null;
    this.notify();
    const kinds = this.filter;
    try {
      const page = await this.rpc(
        "activity",
        { ...(this.scope ?? { board: this.board }), limit: this.limit, ...(kinds.length > 0 ? { kinds: [...kinds] } : {}), ...(after !== undefined ? { after } : {}) },
        this.abort.signal,
      );
      if (epoch !== this.epoch) return;
      const first = after === undefined;
      if (first) {
        this.storeId = cursorStoreId(page.cursor);
        this.mark = cursorSeq(page.cursor);
      }
      for (const event of page.items) {
        this.learn(event);
        if (this.seqs.has(event.seq) || NOT_ACTIVITY.has(event.kind) || isSubscriberEcho(event)) continue;
        this.seqs.add(event.seq);
        this.items.push(event);
      }
      this.next = page.next;
      this.loaded = true;
      if (first) {
        const held = this.held;
        const overflowed = this.heldOverflow;
        this.held = [];
        this.heldOverflow = false;
        if (overflowed) {
          // Never a silent drop: read the first page again, which now includes them.
          void this.load();
          return;
        }
        for (const event of held) this.applyEvent(event);
      }
    } catch (error) {
      if (epoch === this.epoch && !this.disposed) {
        if (after !== undefined && errorCode(error) === "snapshot_required") this.next = undefined;
        this.error = error;
      }
    } finally {
      if (epoch === this.epoch) {
        this.loading = false;
        this.notify();
      }
    }
  }

  /** A board-stream event: prepended when it is new activity the filter admits. */
  applyEvent(event: EventEnvelope): void {
    if (this.disposed) return;
    this.learn(event);
    if (!this.loaded) {
      if (this.heldOverflow) return;
      if (this.held.length >= MAX_HELD) {
        this.heldOverflow = true;
        this.held = [];
      } else {
        this.held.push(event);
      }
      return;
    }
    if (this.storeId !== null && cursorStoreId(event.cursor) !== this.storeId) return;
    if (event.seq <= this.mark || this.seqs.has(event.seq) || !admits(event, this.filter)) return;
    this.seqs.add(event.seq);
    // Newest first; the stream is ordered, so usually the front.
    let index = 0;
    while (index < this.items.length && (this.items[index] as EventEnvelope).seq > event.seq) index += 1;
    this.items.splice(index, 0, event);
    this.notify();
  }

  /** The item an event names (number, title, kind), when known; `resolve` fetches it. */
  item(id: string): ItemInfo | undefined {
    return this.infos.get(id);
  }

  lookupFailed(id: string): boolean {
    return this.lookups.get(id) === "failed";
  }

  /** Looks up an unknown item (`get_item`); a missing one is marked gone. */
  resolve(id: string, retry = false): void {
    const state = this.lookups.get(id);
    if (this.disposed || this.infos.has(id) || state === "pending" || (state === "failed" && !retry)) return;
    const generation = this.generation;
    this.lookups.set(id, "pending");
    if (state === "failed") this.notify();
    void this.rpc("get_item", { item: id }, this.abort.signal).then(
      (result) => {
        if (this.disposed || generation !== this.generation) return;
        this.lookups.delete(id);
        const item = result.item;
        this.remember(id, { number: item.number, title: item.title, kind: item.kind, board: item.board_id }, -1);
      },
      (error: unknown) => {
        if (this.disposed || generation !== this.generation) return;
        if (isRecord(error) && error.code === "not_found") {
          this.lookups.delete(id);
          this.rememberGone(id, -1);
        } else {
          this.lookups.set(id, "failed");
          this.notify();
        }
      },
    );
  }

  /** Remembers event cards and deletions by seq. */
  private learn(event: EventEnvelope): void {
    if (event.kind === "item_deleted") {
      const id = eventItemId(event);
      if (id !== undefined) this.rememberGone(id, event.seq);
      return;
    }
    const data = isRecord(event.data) ? event.data : {};
    const card = isRecord(data.item) ? data.item : null;
    if (card && typeof card.id === "string" && typeof card.number === "number" && typeof card.title === "string") {
      const kind: ItemKind = card.kind === "project" ? "project" : "task";
      const info: ItemInfo = { number: card.number, title: card.title, kind };
      if (typeof card.board_id === "string") info.board = card.board_id;
      // A move names the card's new board's slug in its `to`.
      const to = isRecord(data.to) ? data.to : null;
      if (event.kind === "item_board_changed" && to && to.board_id === card.board_id && typeof to.slug === "string") info.slug = to.slug;
      this.remember(card.id, info, event.seq);
    }
  }

  private rememberGone(id: string, seq: number): void {
    this.remember(id, { number: 0, title: "", kind: id.startsWith("prj_") ? "project" : "task", gone: true }, seq);
  }

  private remember(id: string, info: ItemInfo, seq: number): void {
    // An event wins over older events and lookups; a lookup only fills a gap.
    const held = this.infos.get(id);
    if (held !== undefined && (seq < 0 || held.seq >= seq)) return;
    this.infos.set(id, { ...info, seq });
    this.notify();
  }

  private notify(): void {
    for (const fn of this.listeners) {
      try { fn(); } catch { /* A view callback cannot interrupt the feed. */ }
    }
  }
}
