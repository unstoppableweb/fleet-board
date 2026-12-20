// Server-side filter controller for the board view.
// When the manifest advertises the `query` feature, the board view sends
// active filters to `query_items` (grouped by status, 50 per group) and
// uses `parse_filter` to get a resolved filter for live.ts event gating.
// Framework-agnostic: notifies via a callback when results change.
import { queryStopRetryDelay } from "../api/client";
import type { Cursor, EventEnvelope, ItemCard, ItemKind, Rpc, StatusId } from "../api/types";
import type { QueryGroupsPage } from "../api/types";
import type { ParseFilterResult } from "../api/types";
import type { CardFilters } from "../filters";
import { CARD_CHANGES, requeryOn, tickMs } from "../query/live";
import type { ResolvedFilter } from "../query/filter";

const LIMIT = 50;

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
    parts.push(/[:"()\\]|^\s*-|\bOR\b/.test(trimmed) ? `title:${JSON.stringify(trimmed)}` : trimmed);
  }
  return parts.join(" ");
}

interface GroupState {
  ids: string[];
  total: number;
  next?: string;
}

/**
 * Runs `query_items` grouped by status when filters are active, keeping the
 * results live via SSE events and a periodic tick (for time-sensitive
 * filters).
 */
export class BoardFilterController {
  private groups = new Map<string, GroupState>();
  private resolvedFilter: ResolvedFilter | null = null;
  private currentFilter = "";
  private epoch = 0;
  // Incremented on every query() call. Guards against out-of-order SSE
  // re-queries resolving in a different order than they were sent.
  private querySeq = 0;
  // Set when an SSE event arrives while a query is already in flight, so a
  // single follow-up re-query fires when the in-flight query settles.
  private pendingRequery = false;
  // True while a query for the current filter is in flight (not yet settled).
  private querying = false;
  private tickTimer: ReturnType<typeof setTimeout> | null = null;
  // Replaced on each new main query; aborted on filter change and dispose.
  private queryAbort: AbortController | null = null;
  // Separate controller for paging; not aborted by SSE re-queries.
  private pagingAbort: AbortController | null = null;
  // Per-status paging errors; cleared on retry or new filter.
  private groupErrors = new Map<StatusId, string>();
  // The error from the most recent query; cleared on success.
  private currentError: string | null = null;
  // Status ids whose next-page load is in flight.
  private readonly paging = new Set<StatusId>();

  constructor(
    private readonly rpc: Rpc,
    // boardId is a getter because props.boardId is undefined on initial mount
    // when the board is opened by slug; it resolves to the real id once the
    // snapshot loads.  Capturing a string too early would cause SSE envelope
    // board-id comparisons (brd_... vs slug) to miss events.
    private readonly boardId: () => string,
    private readonly kind: ItemKind,
    private readonly seedCards: (cards: readonly ItemCard[], cursor: Cursor) => void,
    private readonly onChange: () => void,
    private readonly onNotice?: (message: string) => void,
  ) {}

  get active(): boolean {
    return this.currentFilter.trim() !== "";
  }

  /** True while the first query for the current filter text is in flight. */
  get loading(): boolean {
    return this.querying && this.groups.size === 0;
  }

  /** The error from the most recent query, cleared on the next successful one. */
  get error(): string | null {
    return this.currentError;
  }

  idsFor(status: StatusId): readonly string[] {
    return this.groups.get(status)?.ids ?? [];
  }

  hasMore(status: StatusId): boolean {
    return (this.groups.get(status)?.next ?? null) !== null;
  }

  total(status: StatusId): number | undefined {
    return this.groups.get(status)?.total;
  }

  applyEvent(envelope: EventEnvelope): void {
    if (!this.active) return;
    if (envelope.board !== this.boardId()) return;

    // Remove deleted items from groups at once; no re-query needed.
    if (envelope.kind === "item_deleted") {
      const itemId =
        envelope.item ?? (envelope.data as { item_id?: string } | undefined)?.item_id;
      if (itemId !== undefined) {
        this.removeItemLocally(itemId);
        if (this.querying) this.pendingRequery = true;
        this.onChange();
      }
      return;
    }

    // Any event that can change a card-evaluable predicate (moves, edits,
    // claims, attachments, relations) or that live.ts says affects a
    // server-only/catalog clause triggers a coalesced re-query. When
    // resolvedFilter is null (parse in flight or rejected), CARD_CHANGES
    // keeps filtered columns live rather than silently dropping updates.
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

  async setFilter(filters: CardFilters, q: string): Promise<void> {
    const text = filtersToServerText(filters, q);
    if (text === this.currentFilter) return;
    this.currentFilter = text;
    this.epoch++;
    this.stopTick();
    this.groups = new Map();
    this.resolvedFilter = null;
    this.pendingRequery = false;
    this.currentError = null;
    this.paging.clear();
    this.groupErrors.clear();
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

    // Notify before the query so columns show the loading state rather than
    // the previous filter's cards while the new query is in flight.
    this.querying = true;
    this.onChange();
    await this.queryFull(text, this.epoch);
  }

  /** Re-runs the current filter query (called after a snapshot reload). */
  refresh(): void {
    if (!this.active) return;
    // Reload refreshes the snapshot; re-run the full query so results are
    // consistent with the new data, but skip parse_filter when already held.
    if (this.resolvedFilter !== null) {
      void this.queryItems(this.currentFilter, ++this.querySeq);
    } else {
      void this.queryFull(this.currentFilter, this.epoch);
    }
  }

  private queryParams(filter: string, extra?: { group?: StatusId; after?: string }) {
    return { boards: [this.boardId()], kind: this.kind, filter, order: "rank" as const, group_by: "status" as const, limit: LIMIT, ...extra };
  }

  /** Loads the next page for the given status group when a server filter is active. */
  async loadMoreFiltered(statusId: StatusId, force = false): Promise<void> {
    const group = this.groups.get(statusId);
    if (group?.next === undefined || this.paging.has(statusId)) return;
    if (!force && this.groupErrors.has(statusId)) return;
    this.groupErrors.delete(statusId);
    this.paging.add(statusId);
    const myEpoch = this.epoch;
    if (!this.pagingAbort) this.pagingAbort = new AbortController();
    const signal = this.pagingAbort.signal;
    try {
      // query_items with `group` returns a flat page ({ items, next, cursor }).
      const page = await this.queryRpc(
        this.queryParams(this.currentFilter, { group: statusId, after: group.next }),
        signal,
      ) as unknown as { items?: ItemCard[]; next?: string; cursor: Cursor };
      if (myEpoch !== this.epoch || signal.aborted) return;
      const cur = this.groups.get(statusId);
      if (cur === undefined) return;
      const cards = page.items ?? [];
      const seen = new Set(cur.ids);
      this.groups.set(statusId, {
        ids: [...cur.ids, ...cards.map((c) => c.id).filter((id) => !seen.has(id))],
        total: cur.total,
        next: page.next,
      });
      if (cards.length > 0) this.seedCards(cards, page.cursor);
      this.onChange();
    } catch (err) {
      if (signal.aborted || (err instanceof DOMException && err.name === "AbortError")) return;
      this.groupErrors.set(statusId, err instanceof Error ? err.message : String(err));
      this.onChange();
    } finally {
      this.paging.delete(statusId);
    }
  }

  private removeItemLocally(itemId: string): void {
    for (const [k, g] of this.groups) {
      const ids = g.ids.filter((id) => id !== itemId);
      if (ids.length !== g.ids.length) {
        this.groups.set(k, { ...g, ids, total: Math.max(0, g.total - 1) });
      }
    }
  }

  groupError(statusId: StatusId): string | undefined {
    return this.groupErrors.get(statusId);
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
      if (needParse) void this.queryFull(text, this.epoch);
      else void this.queryItems(text, ++this.querySeq);
    }, ms);
  }

  private async queryRpc(
    params: ReturnType<BoardFilterController["queryParams"]>,
    signal: AbortSignal,
  ): Promise<unknown> {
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
    this.querying = false;
    if (this.pendingRequery && this.active && !this.queryAbort?.signal.aborted) {
      this.pendingRequery = false;
      void this.queryItems(this.currentFilter, ++this.querySeq);
    }
  }

  // Runs parse_filter and query_items in parallel (new filter text).
  private async queryFull(text: string, myEpoch: number): Promise<void> {
    const mySeq = ++this.querySeq;
    this.querying = true;
    const signal = this.newAbortSignal();
    try {
      const [parsedResult, queryResult] = await Promise.allSettled([
        this.rpc("parse_filter", { text, boards: [this.boardId()] }, signal),
        this.queryRpc(this.queryParams(text), signal),
      ]);
      if (myEpoch !== this.epoch || mySeq !== this.querySeq) return;
      if (parsedResult.status === "fulfilled") {
        this.resolvedFilter = ((parsedResult.value as ParseFilterResult).resolved ?? null) as unknown as ResolvedFilter | null;
      }
      this.applyQueryResult(queryResult, text, true, signal);
    } finally {
      this.settle(mySeq);
    }
  }

  // Runs only query_items (resolved filter already held; SSE re-query or tick).
  private async queryItems(text: string, mySeq: number): Promise<void> {
    this.querying = true;
    const signal = this.newAbortSignal();
    try {
      const [result] = await Promise.allSettled([this.queryRpc(this.queryParams(text), signal)]);
      if (mySeq !== this.querySeq) return;
      this.applyQueryResult(result, text, false, signal);
    } finally {
      this.settle(mySeq);
    }
  }

  private applyQueryResult(
    result: PromiseSettledResult<unknown>,
    text: string,
    isFirst: boolean,
    signal: AbortSignal,
  ): void {
    if (result.status === "rejected") {
      if (signal.aborted || (result.reason instanceof DOMException && result.reason.name === "AbortError")) {
        return;
      }
      const message = result.reason instanceof Error
        ? result.reason.message
        : String(result.reason);
      this.currentError = message;
      // A background re-query failure keeps the stale results on screen.
      // An initial query failure has nothing to preserve.
      if (isFirst) this.groups = new Map();
      this.scheduleClock(text);
      this.onChange();
      this.onNotice?.(message);
      return;
    }

    this.currentError = null;
    const page = result.value as unknown as QueryGroupsPage;
    const newGroups = new Map<string, GroupState>();
    const cards: ItemCard[] = [];

    if (Array.isArray(page.groups)) {
      for (const group of page.groups) {
        newGroups.set(group.key, {
          ids: (group.items ?? []).map((c) => c.id),
          total: group.total,
          next: group.next,
        });
        for (const card of group.items ?? []) cards.push(card);
      }
    }

    if (!isFirst) {
      for (const [k, g] of newGroups) {
        const prev = this.groups.get(k);
        if (prev && prev.ids.length > g.ids.length) {
          const freshSet = new Set(g.ids);
          const tail = prev.ids
            .filter((id) => !freshSet.has(id))
            .slice(0, Math.max(0, g.total - g.ids.length));
          if (tail.length > 0) {
            const ids = [...g.ids, ...tail];
            const next = ids.length >= g.total ? undefined : prev.next;
            newGroups.set(k, { ...g, ids, next });
          }
        }
      }
    }
    this.groups = newGroups;
    if (cards.length > 0) this.seedCards(cards, page.cursor);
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
