// The "Waiting on you" view's list (`views/WaitingView.tsx`, a lazy chunk),
// from server truth only: the newest successful list read (every page up to
// a cap, newest wait first), plus the address item while its own read shows
// it waits on the viewer. A wait that ends leaves the list on the next read.
// Framework-agnostic.
//
// The session feed (`store/waiting.ts`) holds one page, for the header and
// the quick view. The view reads every page here (`WaitingPages`, up to a
// cap), so the entry carries no paging code.
import type { ItemCard, PageToken, Rpc } from "../api/types";
import { WAITING_PAGE } from "./waiting";

export interface TriageRow {
  card: ItemCard;
}

const newest = (a: ItemCard, b: ItemCard): number => (b.waiting_since ?? 0) - (a.waiting_since ?? 0);

/** The rows: the list read's items, plus the address card when the list lacks its item or holds an older card of it. Newest wait first. */
export const rowsOf = (items: readonly ItemCard[], extra: ItemCard | null): TriageRow[] => {
  const cards = new Map(items.map((card) => [card.id, card]));
  if (extra !== null) {
    const listed = cards.get(extra.id);
    if (listed === undefined || listed.version < extra.version) cards.set(extra.id, extra);
  }
  return [...cards.values()].sort(newest).map((card) => ({ card }));
};

/** The selected row `id` left the list: the row now at its place (the next one), else the one above, else none. */
export const nextAfter = (before: readonly string[], id: string, after: readonly string[]): string | null => {
  const at = before.indexOf(id);
  if (at < 0 || after.length === 0) return null;
  const left = new Set(after);
  // The first row after it that is still listed, else the nearest one above it.
  for (const next of before.slice(at + 1)) if (left.has(next)) return next;
  for (const above of before.slice(0, at).reverse()) if (left.has(above)) return above;
  return after[Math.min(at, after.length - 1)] ?? null;
};

/** The boards the view no longer needs a controller (and a stream) for: no row and not the pane's. */
export const boardsToDrop = (open: Iterable<string>, rows: readonly TriageRow[], pane: string | null): string[] => {
  const used = new Set(rows.map((row) => row.card.board_id));
  if (pane !== null) used.add(pane);
  return [...open].filter((board) => !used.has(board));
};

/** Pages the view reads at once (500 waits): `find_items` pages come in board order, so newest first and the filter need them all. */
export const PAGE_CAP = 10;

/**
 * The view's pages of `find_items { waiting_on }`: every page up to
 * `PAGE_CAP`. Each read re-reads every kept page, so the list stays whole and
 * lists each item once (one read at a time; a call meanwhile is one read
 * after it). Null until the first read: the feed's page shows meanwhile.
 * shortcut: a re-read costs one request per kept page; read only the changed pages, or ask the daemon for waiting_since order, if lists reach the cap often.
 */
export class WaitingPages {
  /** The kept pages' items, newest wait first; null until the first read. */
  items: ItemCard[] | null = null;
  /** More items wait than the kept pages hold. */
  more = false;
  /** Which read produced `items`: reads are numbered as they start (one at a time, so in order). */
  gen = 0;
  /** Reads started so far: a read numbered above this value at some moment started after that moment. */
  started = 0;
  /** Bumped by `clear` and `onInboxReset`: a read that started before it never publishes. */
  private epoch = 0;
  /** Deleted item ids mapped to `started` when deleted: reads started at or before that number cannot bring them back. */
  private readonly deleted = new Map<string, number>();
  private state: "idle" | "running" | "again" = "idle";
  private readonly abort = new AbortController();

  constructor(
    private readonly rpc: Rpc,
    private readonly self: string,
    /** Told after each read (not after `dispose`): `ok` is false when it failed (the items stay as they were). */
    private readonly changed: (ok: boolean) => void,
  ) {}

  /** Every available page up to the cap is already covered by refresh. */
  loadMore(): Promise<void> {
    return Promise.resolve();
  }

  onInboxReset = (): void => {
    this.epoch++;
    this.refresh();
  };

  /** Records that `id` was deleted: removes it now and hides it from any read that started before this delete. */
  noteDeleted(id: string): boolean {
    this.deleted.set(id, this.started);
    if (this.items === null) return false;
    const next = this.items.filter((card) => card.id !== id);
    if (next.length === this.items.length) return false;
    this.items = next;
    return true;
  }

  /** Whether `id` has an active deletion tombstone (no post-delete read has published yet). */
  isDeleted(id: string): boolean {
    return this.deleted.has(id);
  }

  /** A stream reset: the list read so far, and any read in flight, belong to the old timeline. */
  clear(): void {
    this.epoch++;
    this.items = null;
    this.more = false;
    this.deleted.clear();
  }

  /** Reads the kept pages (again): the view opened, or the feed read again (a notice, a board event, Refresh). */
  refresh(): void {
    void this.read();
  }

  dispose(): void {
    this.abort.abort();
  }

  /** A read runs (or is queued after the one that just ended): the items are not yet the newest. */
  get busy(): boolean {
    return this.state !== "idle";
  }

  private async read(): Promise<void> {
    if (this.state !== "idle") {
      this.state = "again";
      return;
    }
    this.state = "running";
    const mine = ++this.started;
    const epoch = this.epoch;
    let ok = false;
    try {
      // By id: a card that moved across a page boundary between two requests is listed once.
      const items = new Map<string, ItemCard>();
      let after: PageToken | undefined;
      let read = 0;
      do {
        const page = await this.rpc("find_items", { waiting_on: this.self, limit: WAITING_PAGE, ...(after === undefined ? {} : { after }) }, this.abort.signal);
        for (const item of page.items) items.set(item.id, item);
        after = page.next;
      } while (after !== undefined && epoch === this.epoch && ++read < PAGE_CAP);
      if (epoch !== this.epoch) return;
      for (const [id, at] of this.deleted) {
        if (at >= mine) items.delete(id);
        else this.deleted.delete(id);
      }
      this.items = [...items.values()].sort(newest);
      this.more = after !== undefined;
      this.gen = mine;
      ok = true;
    } catch {
      // The list stays as it was; Retry or the next change reads again.
    } finally {
      // Set by calls made while this read was in flight (TypeScript cannot see across the await).
      const again = (this.state as WaitingPages["state"]) === "again";
      this.state = "idle";
      if (!this.abort.signal.aborted) {
        // The queued read starts first, so `busy` tells the listener that newer items follow.
        if (again) void this.read();
        if (epoch === this.epoch) this.changed(ok);
      }
    }
  }
}
