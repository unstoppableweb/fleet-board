import { errorCode } from "../api/client";
import type { Cursor, EventEnvelope, ItemCard, ItemId, ItemQuery, PageToken, Rpc } from "../api/types";
import { autoRetryDelay, PageQueue } from "./unifiedLoad";

export interface FavoriteGroup {
  key: string;
  name?: string;
  total: number;
  rows: { id: ItemId; board: string }[];
  next: PageToken | undefined;
  loading: boolean;
  failed: boolean;
}

export class FavoriteQuery {
  readonly locations = new Map<ItemId, string>();
  readonly groups = new Map<string, FavoriteGroup>();
  loading = false;
  failed = false;
  truncated = false;
  private params?: ItemQuery;
  private readonly queue = new PageQueue((job) => job.first ? 0 : 1);
  private readonly reads = new Set<Set<ItemId>>();
  private readonly timers = new Set<ReturnType<typeof setTimeout>>();
  private abort?: AbortController;
  private ready = true;
  private disposed = false;

  constructor(
    private readonly rpc: Rpc,
    private readonly merge: (cards: ItemCard[], cursor: Cursor, signal: AbortSignal) => ReadonlySet<ItemId>,
    private readonly changed: () => void,
    private readonly unauthorized: () => void,
  ) {}

  load(params?: ItemQuery): void {
    if (this.disposed) return;
    this.params = params;
    this.invalidate();
  }

  invalidate(ready = this.ready): void {
    if (this.disposed) return;
    this.ready = ready;
    this.abort?.abort();
    this.abort = undefined;
    this.queue.clear();
    for (const timer of this.timers) clearTimeout(timer);
    this.timers.clear();
    this.reads.clear();
    this.locations.clear();
    this.groups.clear();
    this.truncated = false;
    const params = this.params;
    const count = params?.boards?.length;
    this.failed = count !== undefined && count > 200;
    this.loading = !this.failed && count !== 0;
    if (ready && params && this.loading) {
      this.abort = new AbortController();
      this.request(params, this.abort.signal);
    }
    this.changed();
  }

  more(key: string): void {
    const group = this.groups.get(key);
    if (!group?.next || group.loading || !this.params || !this.abort) return;
    group.loading = true;
    group.failed = false;
    this.request({ ...this.params, group: key, after: group.next }, this.abort.signal, group);
    this.changed();
  }

  applyBoardEvent(event: EventEnvelope): void {
    if (!this.params || this.disposed) return;
    if (event.board && this.params.boards && !this.params.boards.includes(event.board)) return;
    if (event.kind === "item_board_changed" || /^(board_|status_|member_|label_|column_reranked|reset)/.test(event.kind)) {
      this.invalidate();
      return;
    }
    const item = event.item ?? (event.data as { item_id?: unknown } | null)?.item_id;
    if (typeof item !== "string") return;
    if (this.locations.has(item)) this.invalidate();
    else for (const read of this.reads) read.add(item);
  }

  dispose(): void {
    this.load();
    this.disposed = true;
    this.loading = false;
  }

  private request(params: ItemQuery, signal: AbortSignal, group?: FavoriteGroup, attempt = 0): void {
    this.queue.add({
      first: !group,
      category: group?.key ?? "",
      run: async () => {
        if (signal.aborted) return;
        const touched = new Set<ItemId>();
        this.reads.add(touched);
        try {
          const page = await this.rpc("query_items", params, signal);
          if (signal.aborted) return;
          const stale = (card: ItemCard) => touched.has(card.id);
          if (page.items.some(stale) || page.groups?.some((entry) => entry.items?.some(stale))) return this.invalidate();
          const append = (target: FavoriteGroup, cards: ItemCard[], next?: PageToken) => {
            const accepted = this.merge(cards, page.cursor, signal);
            if (signal.aborted) return;
            for (const card of cards) {
              if (this.locations.has(card.id) || !accepted.has(card.id)) continue;
              this.locations.set(card.id, card.board_id);
              target.rows.push({ id: card.id, board: card.board_id });
            }
            target.next = next;
            target.loading = false;
          };
          if (group) append(group, page.items, page.next);
          else {
            if (!page.groups) throw Error("Missing favorite groups");
            for (const { key, name, total, items, next } of page.groups) {
              const target: FavoriteGroup = { key, name, total, next, rows: [], loading: false, failed: false };
              append(target, items ?? [], next);
              if (signal.aborted) return;
              this.groups.set(key, target);
            }
            this.truncated = !!page.groups_truncated;
            this.loading = false;
          }
        } catch (error) {
          if (signal.aborted) return;
          const code = errorCode(error);
          if (code === "unauthorized") return this.unauthorized();
          if (group && (code === "invalid_request" || code === "snapshot_required")) return this.invalidate();
          const delay = autoRetryDelay(error, attempt);
          if (delay !== undefined) {
            const timer = setTimeout(() => {
              this.timers.delete(timer);
              if (!signal.aborted) this.request(params, signal, group, attempt + 1);
            }, delay);
            this.timers.add(timer);
            return;
          }
          const target = group ?? this;
          target.loading = false;
          target.failed = true;
        } finally {
          this.reads.delete(touched);
        }
        if (!signal.aborted) this.changed();
      },
    });
  }
}
