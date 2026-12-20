import { errorCode, wait } from "../api/client";
import { kindOfId, type Cursor, type EventEnvelope, type ItemCard, type ItemId, type ItemQuery, type PageToken, type Rpc } from "../api/types";
import { autoRetryDelay, PageQueue } from "./unifiedLoad";

export interface FavoriteGroup {
  key: string;
  total: number;
  rows: ItemId[];
  next: PageToken | undefined;
  loading: boolean;
  failed: boolean;
}

export class FavoriteQuery {
  locations = new Map<ItemId, string>();
  groups = new Map<string, FavoriteGroup>();
  loading = false;
  failed = false;
  truncated = false;
  #params?: ItemQuery;
  readonly #queue = new PageQueue(() => 0);
  readonly #reads = new Set<Set<ItemId>>();
  #dirty = false;
  #abort?: AbortController;
  #ready = true;
  #disposed = false;

  constructor(
    private readonly rpc: Rpc,
    private readonly merge: (cards: ItemCard[], cursor: Cursor, signal: AbortSignal) => ReadonlySet<ItemId>,
    private readonly changed: () => void,
    private readonly unauthorized: () => void,
  ) {}

  load(params?: ItemQuery): void {
    if (this.#disposed) return;
    this.#params = params;
    this.#start(true);
  }

  invalidate(ready = this.#ready): void {
    if (this.#disposed) return;
    this.#ready = ready;
    if (ready && this.#reads.size) this.#dirty = true;
    else this.#start(!ready);
  }

  #start(clear: boolean): void {
    this.#dirty = false;
    this.#abort?.abort();
    this.#abort = undefined;
    if (clear) {
      this.#queue.clear();
      this.#reads.clear();
      this.locations.clear();
      this.groups.clear();
      this.truncated = false;
    }
    const params = this.#params;
    const count = params?.boards?.length;
    this.failed = count !== undefined && count > 200;
    this.loading = !this.failed && count !== 0;
    if (this.#ready && params && this.loading) {
      this.#abort = new AbortController();
      this.#request(params, this.#abort.signal);
    }
    if (!this.groups.size) this.changed();
  }

  more(key: string): void {
    const group = this.groups.get(key);
    if (!group?.next || group.loading || this.loading || this.#dirty || this.failed || !this.#params || !this.#abort) return;
    group.loading = true;
    group.failed = false;
    this.#request({ ...this.#params, group: key, after: group.next }, this.#abort.signal, group);
    this.changed();
  }

  applyBoardEvent({ board, kind, item, data }: EventEnvelope): void {
    const params = this.#params;
    if (!params || (board && params.boards && !params.boards.includes(board))) return;
    const body = data as { fields?: string[]; item_id?: string; item?: ItemCard; from_status?: string } | null;
    const fields = Array.isArray(body?.fields) ? body.fields : undefined;
    const priority = params.order === "unified";
    if (kind === "board_updated" && (!fields || fields.includes("slug")) && (priority || params.group_by === "board")) return this.invalidate();
    if (priority && kind === "column_reranked") return this.invalidate();
    item ??= body?.item_id ?? body?.item?.id;
    if (typeof item !== "string" || (kindOfId(item) ?? params.kind) !== params.kind) return;
    if (kind === "item_board_changed") return this.invalidate();
    if (kind === "item_updated") {
      if (priority && fields && !fields.some((field) => /^(priority|status|status_category|status_id|rank)$/.test(field))) return;
    } else if (/^item_(claimed|released)$/.test(kind)) {
      if (priority && body?.from_status && body.from_status === body.item?.status_id) return;
    } else if (kind !== "item_moved" && kind !== "item_deleted" &&
      (priority || !/^(owner|subscribers|relations)_changed$/.test(kind))) return;
    if (this.locations.has(item) || this.truncated || [...this.groups.values()].some((group) => group.next !== undefined)) this.invalidate();
    else for (const read of this.#reads) read.add(item);
  }

  dispose(): void {
    this.load();
    this.#disposed = true;
    this.loading = false;
  }

  #request(params: ItemQuery, signal: AbortSignal, group?: FavoriteGroup, attempt = 0): void {
    const touched = new Set<ItemId>();
    this.#reads.add(touched);
    this.#queue.add({
      first: !group,
      category: group?.key ?? "",
      run: async () => {
        if (signal.aborted) return;
        try {
          if (this.#dirty) return;
          const page = await this.rpc("query_items", params, signal);
          if (signal.aborted || this.#dirty) return;
          if (touched.size && (page.groups_truncated || page.groups?.some((entry) =>
            entry.next !== undefined || entry.items?.some((card) => touched.has(card.id))))) return this.invalidate();
          const locations = group ? this.locations : new Map<ItemId, string>();
          const append = (target: FavoriteGroup, cards: ItemCard[], next?: PageToken) => {
            const accepted = this.merge(cards, page.cursor, signal);
            if (signal.aborted) return;
            for (const card of cards) {
              if (locations.has(card.id) || !accepted.has(card.id)) continue;
              locations.set(card.id, card.board_id);
              target.rows.push(card.id);
            }
            target.next = next;
            target.loading = false;
          };
          if (group) append(group, page.items, page.next);
          else {
            if (!page.groups) throw Error();
            const groups = new Map<string, FavoriteGroup>();
            for (const { key, total, items, next } of page.groups) {
              const target: FavoriteGroup = { key, total, next, rows: [], loading: false, failed: false };
              append(target, items ?? [], next);
              if (signal.aborted || this.#dirty) return;
              groups.set(key, target);
            }
            this.groups = groups;
            this.locations = locations;
            this.truncated = !!page.groups_truncated;
            this.loading = false;
          }
        } catch (error) {
          if (signal.aborted) return;
          const code = errorCode(error);
          if (code === "unauthorized") {
            this.dispose();
            return this.unauthorized();
          }
          if (group && (code === "invalid_request" || code === "snapshot_required")) return this.invalidate();
          const delay = autoRetryDelay(error, attempt);
          if (delay !== undefined) {
            await wait(delay, signal);
            if (!signal.aborted && !this.#dirty) this.#request(params, signal, group, attempt + 1);
            return;
          }
          const target = group ?? this;
          target.loading = false;
          target.failed = true;
        } finally {
          this.#reads.delete(touched);
          if (this.#dirty && !this.#reads.size) this.#start(false);
        }
        if (!signal.aborted) this.changed();
      },
    });
  }
}
