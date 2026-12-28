// Server-side grouped filter controllers for the board and unified views.
// When the manifest advertises the `query` feature, active filters go to
// `query_items` (50 per group) and `parse_filter` supplies the resolved
// filter for live.ts SSE event gating. Framework-agnostic.
import { isApiError, queryStopRetryDelay } from "../api/client";
import { redactText } from "../safeLinks";
import type { Cursor, EventEnvelope, ItemCard, ItemKind, ParseFilterResult, QueryGroupsPage, QueryItemsParams, Rpc, StatusId } from "../api/types";
import type { CardFilters } from "../filters";
import type { ResolvedFilter } from "../query/filter";
import { CARD_CHANGES, requeryOn, tickMs } from "../query/live";

export const GROUP_FILTER_LIMIT = 50;
const MAX_REFRESH_PAGES = 4;
const FILTER_ERROR_FALLBACK = "Could not filter tasks.";

/**
 * Formats an error for controller storage and toast notices. Only an
 * `ApiError` keeps its message: first line only (dropping stack frames),
 * tokens stripped via `redactText`, URLs and header/credential values
 * scrubbed. Any other failure (transport or runtime) gets the fixed generic
 * string, never its own text.
 */
export function safeFilterError(err: unknown): string {
  const raw = isApiError(err) ? err.message : "";
  const firstLine = raw.split(/\r?\n/, 1)[0]?.trim() ?? "";
  if (!firstLine) return FILTER_ERROR_FALLBACK;
  const cleaned = redactText(firstLine)
    .replace(/\bhttps?:\/\/[^\s"'<>]+/gi, "[url redacted]")
    .replace(/\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]+/gi, "$1 [redacted]")
    .replace(/\b(authorization|cookie|x-api-key|token|secret|password)\s*[:=]\s*\S+/gi, "$1=[redacted]")
    .slice(0, 200)
    .trim();
  return cleaned || FILTER_ERROR_FALLBACK;
}

/**
 * Converts the board view's structured filters and the `q` text field into
 * a single server filter expression string.
 *
 * Client vs server `q` semantics: the client uses a fuzzy matcher across
 * title, refs, labels and owners. The server treats bare words in the
 * filter text as title substring matches only. When the server filter is
 * active, `q` text applies as a title substring constraint on the server.
 */
export function filtersToServerText(filters: CardFilters, q: string): string {
  const parts: string[] = [];
  if (filters.label) parts.push(`label:${filters.label}`);
  if (filters.project) parts.push(`project:${filters.project}`);
  if (filters.pr?.kind === "pr") parts.push(`pr:${filters.pr.ref.canonical}`);
  else if (filters.pr?.kind === "repo") parts.push(`repo:${filters.pr.repo.canonical}`);
  if (filters.category) parts.push(`status-category:${filters.category}`);
  const ms = filters.staleMs ?? 0;
  if (ms > 0) parts.push(`stale:${ms >= 86_400_000 ? "1d" : ms >= 14_400_000 ? "4h" : "1h"}`);
  const trimmed = q.trim();
  if (trimmed) {
    parts.push(/[:"()\\<>]|^\s*-|\bOR\b/.test(trimmed) ? `title:${JSON.stringify(trimmed)}` : trimmed);
  }
  return parts.join(" ");
}

interface GroupState {
  ids: string[];
  total: number;
  next?: string;
}

/**
 * Shared engine for server-side grouped filtering (`query_items` +
 * `parse_filter`), SSE invalidation, tombstone tracking, and per-group paging.
 */
export abstract class GroupedFilterController {
  protected groups = new Map<string, GroupState>();
  protected resolvedFilter: ResolvedFilter | null = null;
  protected currentFilter = "";
  protected epoch = 0;
  protected querySeq = 0;
  protected refreshGen = 0;
  protected readonly deletedIds = new Set<string>();
  protected pendingRequery = false;
  protected querying = false;
  protected groupsTruncated = false;
  protected hasLoaded = false;
  protected tickTimer: ReturnType<typeof setTimeout> | null = null;
  protected queryAbort: AbortController | null = null;
  protected pagingAbort: AbortController | null = null;
  protected groupErrors = new Map<string, string>();
  protected currentError: string | null = null;
  protected readonly paging = new Map<string, number>();
  private pagingSeq = 0;

  constructor(
    protected readonly rpc: Rpc,
    protected readonly seedCards: (cards: readonly ItemCard[], cursor: Cursor) => void,
    protected readonly onChange: () => void,
    protected readonly onNotice?: (message: string) => void,
  ) {}

  protected abstract acceptsBoard(board: string | undefined): boolean;
  protected abstract parseScope(): { all_boards: true } | { boards: string[] };
  protected abstract queryParams(filter: string, extra?: { group?: string; after?: string }): QueryItemsParams;

  get active(): boolean {
    return this.currentFilter.trim() !== "";
  }

  /** True while the first query for the current filter text is in flight. */
  get loading(): boolean {
    return this.querying && this.groups.size === 0;
  }

  /** True after the current filter has completed at least one successful query. */
  get loaded(): boolean {
    return this.hasLoaded && this.currentError === null;
  }

  /** True when the last result had more groups than the query returned. */
  get truncated(): boolean {
    return this.groupsTruncated;
  }

  /** True while a subsequent page is loading for `groupKey`. */
  pagingGroup(groupKey: string): boolean {
    return this.paging.has(groupKey);
  }

  /** The error from the most recent query, cleared on the next successful one. */
  get error(): string | null {
    return this.currentError;
  }

  complete(group: string): boolean {
    return this.loaded && !this.querying && !this.pendingRequery && !this.truncated &&
      !this.pagingGroup(group) && !this.hasMore(group) && this.groupError(group) === undefined;
  }

  idsFor(group: string): readonly string[] {
    return this.groups.get(group)?.ids ?? [];
  }

  hasMore(group: string): boolean {
    return (this.groups.get(group)?.next ?? null) !== null;
  }

  total(group: string): number | undefined {
    return this.groups.get(group)?.total;
  }

  groupError(group: string): string | undefined {
    return this.groupErrors.get(group);
  }

  applyEvent(envelope: EventEnvelope): void {
    if (!this.active || !this.acceptsBoard(envelope.board)) return;

    if (envelope.kind === "item_deleted") {
      const itemId =
        envelope.item ?? (envelope.data as { item_id?: string } | undefined)?.item_id;
      if (itemId !== undefined) {
        this.deletedIds.add(itemId);
        const wasLoaded = this.removeItemLocally(itemId);
        const hasUnloaded = [...this.groups.values()].some((g) => g.next !== undefined);
        if (this.querying) {
          this.pendingRequery = true;
        } else if (this.paging.size > 0 || (!wasLoaded && hasUnloaded)) {
          void this.queryItems(this.currentFilter, ++this.querySeq);
        }
        this.onChange();
      }
      return;
    }

    const shouldRequery =
      this.resolvedFilter === null ||
      CARD_CHANGES.includes(envelope.kind) ||
      requeryOn(this.resolvedFilter, envelope.kind);

    if (!shouldRequery) return;

    if (this.querying) {
      this.pendingRequery = true;
      return;
    }

    void this.queryItems(this.currentFilter, ++this.querySeq);
  }

  /** Re-runs the current filter query (called after a snapshot reload). */
  refresh(): void {
    if (!this.active) return;
    if (this.resolvedFilter !== null) {
      void this.queryItems(this.currentFilter, ++this.querySeq);
    } else {
      void this.queryFull(this.currentFilter, this.epoch, this.groups.size === 0);
    }
  }

  /** Loads the next page for the given group when a server filter is active. */
  async loadMoreFiltered(groupKey: string, force = false): Promise<void> {
    const group = this.groups.get(groupKey);
    if (group?.next === undefined || this.paging.has(groupKey)) return;
    if (!force && this.groupErrors.has(groupKey)) return;
    this.groupErrors.delete(groupKey);
    const reqId = ++this.pagingSeq;
    this.paging.set(groupKey, reqId);
    this.onChange();
    const myEpoch = this.epoch;
    const myRefreshGen = this.refreshGen;
    if (!this.pagingAbort) this.pagingAbort = new AbortController();
    const signal = this.pagingAbort.signal;
    try {
      const page = await this.queryRpc(
        this.queryParams(this.currentFilter, { group: groupKey, after: group.next }),
        signal,
      ) as unknown as { items?: ItemCard[]; next?: string; cursor: Cursor };
      if (myEpoch !== this.epoch || myRefreshGen !== this.refreshGen || signal.aborted) return;
      const cur = this.groups.get(groupKey);
      if (cur === undefined) return;
      const rawCards = page.items ?? [];
      const cards = rawCards.filter((c) => !this.deletedIds.has(c.id));
      const dropped = rawCards.length - cards.length;
      const seen = new Set(cur.ids);
      const nextIds = [...cur.ids, ...cards.map((c) => c.id).filter((id) => !seen.has(id))];
      this.groups.set(groupKey, {
        ids: nextIds,
        total: Math.max(nextIds.length, cur.total - dropped),
        next: page.next,
      });
      if (cards.length > 0) this.seedCards(cards, page.cursor);
    } catch (err) {
      if (myEpoch !== this.epoch || myRefreshGen !== this.refreshGen) return;
      if (signal.aborted || (err instanceof DOMException && err.name === "AbortError")) return;
      this.groupErrors.set(groupKey, safeFilterError(err));
    } finally {
      if (this.paging.get(groupKey) === reqId) {
        this.paging.delete(groupKey);
        this.onChange();
      }
    }
  }

  protected async resetFilter(text: string): Promise<void> {
    this.currentFilter = text;
    this.epoch++;
    this.refreshGen++;
    this.stopTick();
    this.groups = new Map();
    this.hasLoaded = false;
    this.resolvedFilter = null;
    this.pendingRequery = false;
    this.currentError = null;
    this.paging.clear();
    this.groupErrors.clear();
    this.deletedIds.clear();
    this.groupsTruncated = false;
    this.pagingAbort?.abort();
    this.pagingAbort = null;

    if (!text) {
      this.querySeq++;
      this.querying = false;
      this.queryAbort?.abort();
      this.queryAbort = null;
      this.onChange();
      return;
    }

    this.querying = true;
    this.onChange();
    await this.queryFull(text, this.epoch, true);
  }

  private removeItemLocally(itemId: string): boolean {
    let removed = false;
    for (const [k, g] of this.groups) {
      const ids = g.ids.filter((id) => id !== itemId);
      if (ids.length !== g.ids.length) {
        removed = true;
        this.groups.set(k, { ...g, ids, total: Math.max(0, g.total - 1) });
      }
    }
    return removed;
  }

  private stopTick(): void {
    if (this.tickTimer !== null) {
      clearTimeout(this.tickTimer);
      this.tickTimer = null;
    }
  }

  private scheduleClock(text: string): void {
    this.stopTick();
    const ms = this.resolvedFilter !== null
      ? tickMs(this.resolvedFilter)
      : /\b(?:due|stale):/i.test(text)
      ? 60_000
      : null;
    if (ms === null) return;
    const needParse = this.resolvedFilter === null;
    this.tickTimer = setTimeout(() => {
      this.tickTimer = null;
      if (!this.active || (this.queryAbort?.signal.aborted ?? false)) return;
      if (needParse) void this.queryFull(text, this.epoch, this.groups.size === 0);
      else void this.queryItems(text, ++this.querySeq);
    }, ms);
  }

  private async queryRpc(params: QueryItemsParams, signal: AbortSignal): Promise<unknown> {
    for (let attempt = 0; ; attempt += 1) {
      try {
        return await this.rpc("query_items", params, signal);
      } catch (err) {
        if (signal.aborted || (err instanceof DOMException && err.name === "AbortError")) throw err;
        const delay = queryStopRetryDelay(err, attempt);
        if (delay === undefined) throw err;
        await new Promise<void>((resolve, reject) => {
          if (signal.aborted) return reject(signal.reason);
          const onAbort = () => {
            clearTimeout(timer);
            reject(signal.reason);
          };
          const timer = setTimeout(() => {
            signal.removeEventListener("abort", onAbort);
            resolve();
          }, delay);
          signal.addEventListener("abort", onAbort, { once: true });
        });
      }
    }
  }

  private newAbortSignal(): AbortSignal {
    this.queryAbort?.abort();
    this.queryAbort = new AbortController();
    return this.queryAbort.signal;
  }

  private settle(mySeq: number): void {
    if (mySeq !== this.querySeq) return;
    const wasQuerying = this.querying;
    this.querying = false;
    if (this.pendingRequery && this.active && !this.queryAbort?.signal.aborted) {
      this.pendingRequery = false;
      void this.queryItems(this.currentFilter, ++this.querySeq);
    } else if (wasQuerying) {
      this.onChange();
    }
  }

  private async queryFull(text: string, myEpoch: number, isFirst: boolean): Promise<void> {
    const mySeq = ++this.querySeq;
    this.querying = true;
    const signal = this.newAbortSignal();
    try {
      const [parsedResult, queryResult] = await Promise.allSettled([
        this.rpc("parse_filter", { text, ...this.parseScope() }, signal),
        this.queryRpc(this.queryParams(text), signal),
      ]);
      if (myEpoch !== this.epoch || mySeq !== this.querySeq) return;
      if (parsedResult.status === "fulfilled") {
        this.resolvedFilter = ((parsedResult.value as ParseFilterResult).resolved ?? null) as unknown as ResolvedFilter | null;
      }
      await this.applyQueryResult(queryResult, text, isFirst, myEpoch, mySeq, signal);
    } finally {
      this.settle(mySeq);
    }
  }

  private async queryItems(text: string, mySeq: number): Promise<void> {
    const myEpoch = this.epoch;
    this.querying = true;
    this.onChange();
    const signal = this.newAbortSignal();
    try {
      const [result] = await Promise.allSettled([this.queryRpc(this.queryParams(text), signal)]);
      if (myEpoch !== this.epoch || mySeq !== this.querySeq) return;
      await this.applyQueryResult(result, text, false, myEpoch, mySeq, signal);
    } finally {
      this.settle(mySeq);
    }
  }

  private async applyQueryResult(
    result: PromiseSettledResult<unknown>,
    text: string,
    isFirst: boolean,
    myEpoch: number,
    mySeq: number,
    signal: AbortSignal,
  ): Promise<void> {
    if (result.status === "rejected") {
      if (signal.aborted || (result.reason instanceof DOMException && result.reason.name === "AbortError")) {
        return;
      }
      const message = safeFilterError(result.reason);
      this.currentError = message;
      if (isFirst) this.groups = new Map();
      this.scheduleClock(text);
      this.querying = false;
      this.onChange();
      this.onNotice?.(message);
      return;
    }

    this.currentError = null;
    const page = result.value as unknown as QueryGroupsPage;
    const newGroups = new Map<string, GroupState>();
    const newGroupErrors = new Map<string, string>();
    const batches: Array<[ItemCard[], Cursor]> = [];
    const keep = (c: ItemCard): boolean => !this.deletedIds.has(c.id);
    const firstCards: ItemCard[] = [];

    if (Array.isArray(page.groups)) {
      for (const group of page.groups) {
        const raw = group.items ?? [];
        const live = raw.filter(keep);
        const ids = live.map((c) => c.id);
        newGroups.set(group.key, {
          ids,
          total: Math.max(ids.length, group.total - (raw.length - live.length)),
          next: group.next,
        });
        firstCards.push(...live);
      }
    }
    if (firstCards.length > 0) batches.push([firstCards, page.cursor]);

    if (!isFirst) {
      for (const [k, g] of newGroups) {
        const target = this.groups.get(k)?.ids.length ?? 0;
        let cur = g;
        let fetched = 0;
        while (cur.ids.length < target && cur.next !== undefined && fetched < MAX_REFRESH_PAGES) {
          fetched += 1;
          try {
            const extra = await this.queryRpc(
              this.queryParams(text, { group: k, after: cur.next }),
              signal,
            ) as unknown as { items?: ItemCard[]; next?: string; cursor: Cursor };
            if (myEpoch !== this.epoch || mySeq !== this.querySeq || signal.aborted) return;
            const rawExtra = extra.items ?? [];
            const liveExtra = rawExtra.filter(keep);
            const seen = new Set(cur.ids);
            const merged = [...cur.ids, ...liveExtra.map((c) => c.id).filter((id) => !seen.has(id))];
            cur = {
              ids: merged,
              total: Math.max(merged.length, cur.total - (rawExtra.length - liveExtra.length)),
              next: extra.next,
            };
            if (liveExtra.length > 0) batches.push([liveExtra, extra.cursor]);
          } catch (err) {
            if (signal.aborted || (err instanceof DOMException && err.name === "AbortError")) return;
            newGroupErrors.set(k, safeFilterError(err));
            break;
          }
        }
        newGroups.set(k, cur);
      }
    }

    if (myEpoch !== this.epoch || mySeq !== this.querySeq || signal.aborted) return;
    if (this.deletedIds.size > 0) {
      for (const g of newGroups.values()) {
        const liveIds = g.ids.filter((id) => !this.deletedIds.has(id));
        g.total = Math.max(liveIds.length, g.total - (g.ids.length - liveIds.length));
        g.ids = liveIds;
      }
    }
    this.refreshGen++;
    this.pagingAbort?.abort();
    this.pagingAbort = null;
    this.paging.clear();
    this.groups = newGroups;
    this.groupErrors = newGroupErrors;
    this.hasLoaded = true;
    this.groupsTruncated = Boolean(page.groups_truncated);
    for (const [bCards, bCur] of batches) {
      const liveBatch = bCards.filter(keep);
      if (liveBatch.length > 0) this.seedCards(liveBatch, bCur);
    }
    this.querying = false;
    this.onChange();
    this.scheduleClock(text);
  }

  dispose(): void {
    this.querySeq++;
    this.queryAbort?.abort();
    this.pagingAbort?.abort();
    this.stopTick();
  }
}

/**
 * Runs `query_items` grouped by status for one board when filters are active.
 */
export class BoardFilterController extends GroupedFilterController {
  constructor(
    rpc: Rpc,
    private readonly boardId: () => string,
    private readonly kind: ItemKind,
    seedCards: (cards: readonly ItemCard[], cursor: Cursor) => void,
    onChange: () => void,
    onNotice?: (message: string) => void,
  ) {
    super(rpc, seedCards, onChange, onNotice);
  }

  protected acceptsBoard(board: string | undefined): boolean {
    return board === this.boardId();
  }

  protected parseScope(): { boards: string[] } {
    return { boards: [this.boardId()] };
  }

  protected queryParams(filter: string, extra?: { group?: StatusId; after?: string }): QueryItemsParams {
    return {
      boards: [this.boardId()],
      kind: this.kind,
      filter,
      order: "rank",
      group_by: "status",
      limit: GROUP_FILTER_LIMIT,
      ...extra,
    };
  }

  async setFilter(filters: CardFilters, q: string): Promise<void> {
    const text = filtersToServerText(filters, q);
    if (text === this.currentFilter) return;
    await this.resetFilter(text);
  }
}
