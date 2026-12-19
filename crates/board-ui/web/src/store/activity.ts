// Activity panels show the newest events first. Only board and project
// feeds use the board stream. The daemon filters My Activity by actor.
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
import { cardKey, hasLevelChange, hasMentionChange, isSubscriberEcho } from "../history";
import { itemHash } from "../route";
import { redactText } from "../safeLinks";
import { errorCode } from "../api/client";
import { cursorSeq, cursorStoreId, type ActivityKind, type ActivityParams, type EventEnvelope, type ItemKind, type PageToken, type Rpc } from "../api/types";
import { agentLabel } from "./agents";

export const ACTIVITY_PAGE = 50;
export const PROJECT_ACTIVITY_PAGE = 200;
/** Live events held while the first page loads (more and the page is simply read again). */
export const MAX_HELD = 1000;

export function actorLabel(event: EventEnvelope, displayName?: string): string {
  const name = event.actor && event.actor_name && !displayName
    ? agentLabel({ name: event.actor_name })
    : redactText(displayName || event.actor_name || "administrator");
  return name + (event.via === "local_admin" ? " (as local admin)" : "");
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
  restarting = false;
  error: unknown = null;
  private readonly scope: ActivityParams;
  private readonly resolveRefs: boolean;
  private filter: ActivityKind[] = [];
  private epoch = 0;
  private seen = new Set<number | string>();
  /** Live events after this seq are new (the first page's cursor). */
  private mark = -1;
  private storeId: string | null = null;
  private held: EventEnvelope[] = [];
  private heldOverflow = false;
  private disposed = false;
  private readonly infos = new Map<string, ItemInfo & { seq: number }>();
  private readonly lookups = new Map<string, "pending" | "missing" | string[]>();
  private readonly actorNames = new Map<string, string | undefined>();
  private readonly listeners = new Set<() => void>();
  private abort = new AbortController();
  private readonly queued: string[] = [];

  constructor(
    private readonly rpc: Rpc,
    target: string | { mine: true; resolveRefs?: boolean },
    project?: { project: string },
    /** Page size for `activity` reads (default: `ACTIVITY_PAGE`). */
    private readonly limit = ACTIVITY_PAGE,
  ) {
    this.scope = typeof target === "string" ? project ?? { board: target } : { all_boards: true, source: "me" };
    this.resolveRefs = typeof target !== "string" && target.resolveRefs === true;
  }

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
    if (!this.scope.all_boards) return this.abort.abort();
    this.reset();
    this.loading = false;
    this.restarting = false;
    this.error = null;
    this.filter = [];
    delete this.scope.boards;
    delete this.scope.projects;
    this.listeners.clear();
  }

  setFilters(boards: readonly string[], projects: readonly string[], kinds: readonly ActivityKind[] = this.filter): Promise<void> {
    if (!this.scope.all_boards) throw new Error("These filters require My Activity.");
    if (boards.length) this.scope.boards = [...boards];
    else delete this.scope.boards;
    if (projects.length) this.scope.projects = [...projects];
    else delete this.scope.projects;
    return this.setKinds(kinds);
  }

  /** Changes the kind filter (empty: everything) and reads the first page again. */
  setKinds(kinds: readonly ActivityKind[]): Promise<void> {
    this.filter = ACTIVITY_FILTERS.map((f) => f.kind).filter((kind) => kinds.includes(kind));
    return this.load();
  }

  private forgetItems(): void {
    this.abort.abort();
    if (!this.disposed) this.abort = new AbortController();
    this.infos.clear();
    this.lookups.clear();
    this.actorNames.clear();
    this.queued.length = 0;
  }

  reload(): Promise<void> {
    if (!this.scope.all_boards) this.forgetItems();
    return this.load();
  }

  private reset(): void {
    if (this.scope.all_boards) this.forgetItems();
    this.items = [];
    this.seen.clear();
    this.next = undefined;
    this.loaded = false;
    this.mark = -1;
    this.held = [];
    this.heldOverflow = false;
  }

  /** Reads the first page (a new epoch: the list empties): a filter change, a retry, or `reload`. */
  async load(): Promise<void> {
    if (this.disposed) return;
    const epoch = ++this.epoch;
    this.reset();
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
        { ...this.scope, limit: this.limit, ...(kinds.length > 0 ? { kinds: [...kinds] } : {}), ...(after !== undefined ? { after } : {}) },
        this.abort.signal,
      );
      if (epoch !== this.epoch) return;
      const first = after === undefined;
      if (first) {
        this.storeId = cursorStoreId(page.cursor);
        this.mark = cursorSeq(page.cursor);
      }
      for (const event of page.items) {
        if (!this.scope.all_boards || event.kind === "item_deleted") this.learn(event);
        if (epoch !== this.epoch) return;
        const key = this.scope.all_boards && event.kind === "item_board_changed" ? cardKey(event) ?? event.seq : event.seq;
        if (this.seen.has(key) || NOT_ACTIVITY.has(event.kind) || isSubscriberEcho(event)) continue;
        this.seen.add(key);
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
        const code = errorCode(error);
        if (after !== undefined && code === "snapshot_required") {
          if (this.scope.all_boards) {
            this.restarting = true;
            return this.load();
          }
          this.next = undefined;
        }
        if (this.scope.all_boards && (code === "not_found" || code === "forbidden" || code === "unauthorized" || code === "invalid_request")) this.reset();
        this.error = error;
      }
    } finally {
      if (epoch === this.epoch) {
        this.loading = false;
        this.restarting = false;
        this.notify();
      }
    }
  }

  /** A board-stream event: prepended when it is new activity the filter admits. */
  applyEvent(event: EventEnvelope): void {
    if (this.disposed || this.scope.all_boards) return;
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
    if (event.seq <= this.mark || this.seen.has(event.seq) || !admits(event, this.filter)) return;
    this.seen.add(event.seq);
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

  actorDisplayName(id: string | null): string | undefined {
    if (id === null || this.disposed) return;
    if (!this.actorNames.has(id)) {
      const signal = this.abort.signal;
      this.actorNames.set(id, undefined);
      void this.rpc("get_agent", { agent: id }, signal).then(({ agent }) => {
        if (signal.aborted || !agent.display_name) return;
        this.actorNames.set(id, agent.display_name);
        this.notify();
      }, () => {});
    }
    return this.actorNames.get(id);
  }

  lookupFailed(id: string): boolean {
    return Array.isArray(this.lookups.get(id));
  }

  /** My Activity needs current references, even when an event includes a card. */
  resolve(id: string, retry = false): void {
    if (this.disposed || this.infos.has(id)) return;
    const state = this.lookups.get(id);
    if (state) {
      if (retry && Array.isArray(state)) {
        for (const ref of state) {
          this.lookups.delete(ref);
          this.resolve(ref);
        }
        this.notify();
      }
      return;
    }
    this.lookups.set(id, "pending");
    if (!this.scope.all_boards) return void this.lookup(id);
    if (this.queued.push(id) === 1) {
      const signal = this.abort.signal;
      queueMicrotask(() => void this.resolveQueue(signal));
    }
  }

  private async resolveQueue(signal: AbortSignal): Promise<void> {
    while (!signal.aborted && this.queued.length) {
      const refs = this.queued.slice(0, this.resolveRefs ? 100 : 4);
      if (this.resolveRefs) {
        const result = await this.rpc("resolve_items", { refs }, signal).catch(() => undefined);
        if (signal.aborted) return;
        const items = new Map(result?.items.map(({ ref, item }) => [ref, item] as const));
        for (const id of refs) {
          const item = items.get(id);
          if (item?.id === id && !this.infos.has(id)) {
            this.infos.set(id, { number: item.number, title: item.title, kind: item.kind, board: item.board_id, slug: item.board_slug, seq: -1 });
          }
          if (this.infos.has(id)) this.lookups.delete(id);
          else this.lookups.set(id, result ? "missing" : refs);
        }
        this.notify();
      } else {
        await Promise.all(refs.map((id) => this.lookup(id)));
      }
      if (signal.aborted) return;
      this.queued.splice(0, refs.length);
    }
  }

  private lookup(id: string): Promise<void> {
    const signal = this.abort.signal;
    return this.rpc("get_item", { item: id }, signal).then(
      (result) => {
        if (signal.aborted) return;
        this.lookups.delete(id);
        const item = result.item;
        this.remember(id, { number: item.number, title: item.title, kind: item.kind, board: item.board_id }, -1);
      },
      (error: unknown) => {
        if (signal.aborted) return;
        const missing = errorCode(error) === "not_found";
        if (!this.scope.all_boards && missing) {
          this.lookups.delete(id);
          this.rememberGone(id, -1);
        } else {
          this.lookups.set(id, missing ? "missing" : [id]);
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
