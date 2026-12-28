import { errorCode, wait } from "../api/client";
import { cursorSeq, cursorStoreId, kindOfId, type Cursor, type EventEnvelope, type ItemCard, type ItemGroup, type ItemId, type ItemQuery, type PageToken, type Rpc } from "../api/types";
import { autoRetryDelay, PageQueue } from "./unifiedLoad";

export interface FavoriteGroup {
  key: string;
  total: number;
  rows: ItemId[];
  next: PageToken | undefined;
  loading: boolean;
  failed: boolean;
}

function snapshotSeq(cursor?: Cursor, store?: string): number {
  return cursor && store === cursorStoreId(cursor) ? cursorSeq(cursor) : -1;
}

export class FavoriteQuery {
  locations = new Map<ItemId, string>();
  groups = new Map<string, FavoriteGroup>();
  loading = false;
  failed = false;
  truncated = false;
  #params?: ItemQuery;
  readonly #queue = new PageQueue(() => 0);
  #reads = 0;
  #cursor?: Cursor;
  #store?: string;
  #events?: Map<ItemId, number>;
  #dirty = false;
  #recheck = false;
  #settle?: ReturnType<typeof setTimeout>;
  #abort?: AbortController;
  #discovery?: AbortSignal;
  #ready = true;
  #disposed = false;

  constructor(
    private readonly rpc: Rpc,
    private readonly merge: (cards: ItemCard[], cursor: Cursor, signal: AbortSignal) => ReadonlySet<ItemId>,
    private readonly changed: () => void,
    private readonly unauthorized: () => void,
  ) {}

  get complete(): boolean {
    return this.#ready && !this.loading && !this.#events && !this.#settle && !this.failed && !this.truncated;
  }

  load(params?: ItemQuery): void {
    if (this.#disposed) return;
    this.#params = params;
    this.#start(true);
  }

  async discover<Boards>(signal: AbortSignal, read: () => Promise<Boards>, add: (boards: Boards) => void): Promise<void> {
    if (this.#discovery === signal) return;
    this.#discovery = signal;
    for (let attempt = 0; !signal.aborted; attempt++) {
      try {
        const boards = await read();
        if (!signal.aborted) add(boards);
        return;
      } catch (error) {
        if (signal.aborted) return;
        if (errorCode(error) === "unauthorized") return this.unauthorized();
        const delay = autoRetryDelay(error, attempt);
        if (delay === undefined) {
          this.failed = true;
          return this.changed();
        }
        await wait(delay, signal).catch(() => undefined);
      }
    }
  }

  invalidate(ready = this.#ready): void {
    if (this.#disposed) return;
    this.#ready = ready;
    if (ready && this.#reads) this.#dirty = this.#recheck = true;
    else this.#start(!ready);
  }

  #start(clear: boolean, restarts = 0): void {
    clearTimeout(this.#settle);
    this.#settle = undefined;
    this.#dirty = this.#recheck = false;
    this.#abort?.abort();
    this.#abort = undefined;
    this.#store = undefined;
    this.#events = undefined;
    if (clear) {
      this.#queue.clear();
      this.#reads = 0;
      this.#cursor = undefined;
      this.locations.clear();
      this.groups.clear();
      this.truncated = false;
    }
    const params = this.#params;
    const count = params?.boards?.length;
    this.failed = count !== undefined && count > 200;
    const readable = !this.failed && count !== 0;
    this.loading = readable && !this.#cursor;
    if (this.#ready && params && readable) {
      this.#events = new Map();
      this.#abort = new AbortController();
      this.#request(params, this.#abort.signal, restarts);
    }
    this.changed();
  }

  more(key: string): void {
    const group = this.groups.get(key);
    if (!group?.next || group.loading || this.#events || this.#dirty || this.failed || !this.#params || !this.#abort) return;
    group.loading = true;
    group.failed = false;
    this.#request({ ...this.#params, group: key, after: group.next }, this.#abort.signal, 0, group);
    this.changed();
  }

  #affected(item: ItemId): boolean {
    return !item || this.locations.has(item) || this.truncated || [...this.groups.values()].some((group) => group.next !== undefined);
  }

  #stale(cursor: Cursor, partial = false): boolean {
    const through = snapshotSeq(cursor, this.#store);
    for (const [item, seq] of this.#events!) {
      if (seq > through && (partial || this.#affected(item))) return true;
    }
    return false;
  }

  #afterBurst(): void {
    clearTimeout(this.#settle);
    this.#settle = setTimeout(() => this.invalidate(), 250);
  }

  #touch({ cursor, seq = Infinity }: EventEnvelope, item = ""): void {
    const store = cursor && cursorStoreId(cursor);
    if (this.#events) {
      this.#store ??= store;
      this.#events.set(item, store && store === this.#store ? Math.max(this.#events.get(item) ?? 0, seq) : Infinity);
    } else if (seq > snapshotSeq(this.#cursor, store) && this.#affected(item)) return this.#settle ? this.#afterBurst() : this.invalidate();
  }

  applyBoardEvent(event: EventEnvelope): void {
    const { board, kind, data } = event;
    const params = this.#params;
    if (!params || (board && params.boards && !params.boards.includes(board))) return;
    const body = data as { fields?: string[]; item_id?: string; item?: ItemCard; from_status?: string } | null;
    const fields = Array.isArray(body?.fields) ? body.fields : undefined;
    const priority = params.order === "unified";
    if (kind === "board_updated" && (!fields || fields.includes("slug")) && (priority || params.group_by === "board")) return this.#touch(event);
    if (priority && kind === "column_reranked") return this.#touch(event);
    const item = event.item ?? body?.item_id ?? body?.item?.id;
    if (typeof item !== "string" || (kindOfId(item) ?? params.kind) !== params.kind) return;
    if (kind === "item_board_changed") return this.#touch(event);
    if (kind === "item_updated") {
      if (priority && fields && !fields.some((field) => /^(priority|status|status_category|status_id|rank)$/.test(field))) return;
    } else if (/^item_(claimed|released)$/.test(kind)) {
      if (priority && body?.from_status && body.from_status === body.item?.status_id) return;
    } else if (kind !== "item_moved" && kind !== "item_deleted" &&
      (priority || !/^(owner|subscribers|relations)_changed$/.test(kind))) return;
    this.#touch(event, item);
  }

  dispose(): void {
    this.load();
    this.#disposed = true;
    this.loading = false;
  }

  #request(params: ItemQuery, signal: AbortSignal, restarts: number, group?: FavoriteGroup, attempt = 0): void {
    const restart = restarts < 2;
    const stopped = () => signal.aborted || (restart && this.#dirty);
    this.#reads++;
    this.#queue.add({
      first: !group,
      category: group?.key ?? "",
      run: async () => {
        let continuation = !!group;
        try {
          if (stopped()) return;
          const page = await this.rpc("query_items", params, signal);
          if (stopped()) return;
          const locations = group ? this.locations : new Map<ItemId, string>();
          const append = (target: FavoriteGroup, { items: cards = [], next }: Pick<ItemGroup, "items" | "next">, cursor = page.cursor) => {
            const accepted = this.merge(cards, cursor, signal);
            if (stopped()) return false;
            for (const card of cards) {
              if (locations.has(card.id) || !accepted.has(card.id)) continue;
              locations.set(card.id, card.board_id);
              target.rows.push(card.id);
            }
            target.next = next;
            target.loading = false;
            return true;
          };
          if (group) append(group, page);
          else {
            if (!page.groups) throw Error();
            const groups = new Map<string, FavoriteGroup>();
            for (const entry of page.groups) {
              const { key, total } = entry;
              const target: FavoriteGroup = { key, total, next: undefined, rows: [], loading: false, failed: false };
              if (!append(target, entry)) return;
              const previous = this.groups.get(key);
              const depth = previous ? Math.min(previous.rows.length, previous.total, total) : 0;
              while (!this.#dirty && target.next && target.rows.length < depth) {
                continuation = true;
                const more = await this.rpc("query_items", { ...params, group: key, after: target.next }, signal);
                if (signal.aborted) return;
                this.#dirty ||= this.#stale(page.cursor, true);
                if (stopped()) return;
                if (this.#dirty || more.next === target.next) break;
                if (!append(target, more, more.cursor)) return;
              }
              groups.set(key, target);
            }
            this.groups = groups;
            this.locations = locations;
            this.truncated = !!page.groups_truncated;
            this.loading = false;
            this.#cursor = page.cursor;
            const stale = this.#stale(page.cursor);
            this.#dirty = this.#recheck || (restart && stale);
            if (stale && !this.#dirty) this.#afterBurst();
          }
        } catch (error) {
          if (signal.aborted) return;
          const code = errorCode(error);
          if (code === "unauthorized") {
            this.dispose();
            return this.unauthorized();
          }
          if (continuation && (code === "invalid_request" || code === "snapshot_required")) return this.invalidate();
          const delay = autoRetryDelay(error, attempt);
          if (delay !== undefined) {
            await wait(delay, signal);
            if (!stopped() && !this.#recheck) this.#request(params, signal, restarts, group, attempt + 1);
            return;
          }
          const target = group ?? this;
          target.loading = false;
          target.failed = true;
        } finally {
          if (!signal.aborted && --this.#reads === 0) {
            this.#events = undefined;
            if (this.#dirty) this.#start(false, restarts + 1);
          }
        }
        this.changed();
      },
    });
  }
}
