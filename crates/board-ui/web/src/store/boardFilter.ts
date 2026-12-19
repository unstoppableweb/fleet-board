// Server-side filter controller for the board view.
// When the manifest advertises the `query` feature, the board view sends
// active filters to `query_items` (grouped by status, 50 per group) and
// uses `parse_filter` to get a resolved filter for live.ts event gating.
// Framework-agnostic: notifies via a callback when results change.
import type { EventEnvelope, ItemCard, ItemKind, Rpc, StatusId } from "../api/types";
import type { QueryGroupsPage } from "../api/types";
import type { ParseFilterResult } from "../api/types";
import { filtersActive, type CardFilters } from "../filters";
import { requeryOn, tickMs } from "../query/live";
import type { ResolvedFilter } from "../query/filter";

const LIMIT = 50;

/**
 * Converts the board view's structured filters and the `q` text field into
 * a single server filter expression string.
 *
 * Client vs server `q` semantics: the client uses a fuzzy matcher across
 * title, refs, labels and owners. The server treats bare words in the
 * filter text as title substring matches only. When the server filter is
 * active, `q` terms narrow by title; remove them for cross-field matching.
 */
export function filtersToServerText(filters: CardFilters, q: string): string {
  const parts: string[] = [];
  if (filters.label) parts.push(`label:${filters.label}`);
  if (filters.project === "none") parts.push("project:none");
  else if (filters.project) parts.push(`project:${filters.project}`);
  if (filters.pr?.kind === "pr") parts.push(`pr:${filters.pr.ref.canonical}`);
  else if (filters.pr?.kind === "repo") parts.push(`repo:${filters.pr.repo.canonical}`);
  if (filters.category) parts.push(`status_category:${filters.category}`);
  if ((filters.staleMs ?? 0) > 0) {
    const ms = filters.staleMs!;
    if (ms >= 86_400_000) parts.push("stale:1d");
    else if (ms >= 14_400_000) parts.push("stale:4h");
    else parts.push("stale:1h");
  }
  const trimmed = q.trim();
  if (trimmed) parts.push(trimmed);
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
  private currentOrder: "rank" | "activity" = "rank";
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
  private readonly abort = new AbortController();

  constructor(
    private readonly rpc: Rpc,
    // boardId is a getter because props.boardId is undefined on initial mount
    // when the board is opened by slug; it resolves to the real id once the
    // snapshot loads.  Capturing a string too early would cause SSE envelope
    // board-id comparisons (brd_... vs slug) to miss events.
    private readonly boardId: () => string,
    private readonly kind: ItemKind,
    private readonly seedCards: (cards: readonly ItemCard[]) => void,
    private readonly onChange: () => void,
    private readonly onError?: (err: unknown) => void,
  ) {}

  get active(): boolean {
    return this.currentFilter.trim() !== "";
  }

  /** True while the first query for the current filter text is in flight. */
  get loading(): boolean {
    return this.querying && this.groups.size === 0;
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
    if (this.resolvedFilter !== null && !requeryOn(this.resolvedFilter, envelope.kind)) return;
    // If a query is already in flight, coalesce: set a flag and let the
    // in-flight query's completion trigger one follow-up instead.
    if (this.querying) {
      this.pendingRequery = true;
      return;
    }
    if (this.resolvedFilter === null) return;
    // parse_filter result is already held; skip it and only re-query items.
    void this.queryItems(this.currentFilter, this.currentOrder, ++this.querySeq);
  }

  async setFilter(filters: CardFilters, q: string, order: "rank" | "activity" = "rank"): Promise<void> {
    const text = (filtersActive(filters) || q.trim()) ? filtersToServerText(filters, q) : "";
    if (text === this.currentFilter && order === this.currentOrder) return;
    const textChanged = text !== this.currentFilter;
    this.currentFilter = text;
    this.currentOrder = order;
    this.epoch++;
    this.stopTick();

    if (!text) {
      this.querySeq++;
      this.querying = false;
      this.pendingRequery = false;
      this.groups = new Map();
      this.resolvedFilter = null;
      this.onChange();
      return;
    }

    // When only the order changed and we already have a resolved filter,
    // skip parse_filter and re-query items only.
    if (!textChanged && this.resolvedFilter !== null) {
      await this.queryItems(text, order, ++this.querySeq);
    } else {
      await this.queryFull(text, order, this.epoch);
    }
  }

  /** Re-runs the current filter query (called after a snapshot reload). */
  refresh(): void {
    if (!this.active) return;
    // Reload refreshes the snapshot; re-run the full query so results are
    // consistent with the new data, but skip parse_filter when already held.
    if (this.resolvedFilter !== null) {
      void this.queryItems(this.currentFilter, this.currentOrder, ++this.querySeq);
    } else {
      void this.queryFull(this.currentFilter, this.currentOrder, this.epoch);
    }
  }

  private stopTick(): void {
    if (this.tickTimer !== null) {
      clearTimeout(this.tickTimer);
      this.tickTimer = null;
    }
  }

  private scheduleTick(filter: ResolvedFilter, text: string, order: "rank" | "activity"): void {
    this.stopTick();
    const ms = tickMs(filter);
    if (ms === null) return;
    this.tickTimer = setTimeout(() => {
      this.tickTimer = null;
      if (!this.active || this.abort.signal.aborted) return;
      void this.queryItems(text, order, ++this.querySeq);
    }, ms);
  }

  // Runs parse_filter and query_items in parallel (new filter text).
  private async queryFull(text: string, order: "rank" | "activity", myEpoch: number): Promise<void> {
    const mySeq = ++this.querySeq;
    this.querying = true;
    try {
      const [parsedResult, queryResult] = await Promise.allSettled([
        this.rpc(
          "parse_filter",
          { filter: text, boards: [this.boardId()], kind: this.kind },
          this.abort.signal,
        ),
        this.rpc(
          "query_items",
          { boards: [this.boardId()], kind: this.kind, filter: text, order, group_by: "status", limit: LIMIT },
          this.abort.signal,
        ),
      ]);

      if (myEpoch !== this.epoch || mySeq !== this.querySeq) return;

      if (parsedResult.status === "fulfilled") {
        this.resolvedFilter = (parsedResult.value as ParseFilterResult).filter as unknown as ResolvedFilter;
      }

      this.applyQueryResult(queryResult, text, order);
    } finally {
      if (mySeq === this.querySeq) {
        this.querying = false;
        if (this.pendingRequery && this.active && !this.abort.signal.aborted) {
          this.pendingRequery = false;
          void this.queryItems(this.currentFilter, this.currentOrder, ++this.querySeq);
        }
      }
    }
  }

  // Runs only query_items (resolved filter already held; order change or SSE re-query).
  private async queryItems(text: string, order: "rank" | "activity", mySeq: number): Promise<void> {
    this.querying = true;
    try {
      let result: PromiseSettledResult<unknown>;
      try {
        const value = await this.rpc(
          "query_items",
          { boards: [this.boardId()], kind: this.kind, filter: text, order, group_by: "status", limit: LIMIT },
          this.abort.signal,
        );
        result = { status: "fulfilled", value };
      } catch (err) {
        result = { status: "rejected", reason: err };
      }

      if (mySeq !== this.querySeq) return;

      this.applyQueryResult(result, text, order);
    } finally {
      if (mySeq === this.querySeq) {
        this.querying = false;
        if (this.pendingRequery && this.active && !this.abort.signal.aborted) {
          this.pendingRequery = false;
          void this.queryItems(this.currentFilter, this.currentOrder, ++this.querySeq);
        }
      }
    }
  }

  private applyQueryResult(
    result: PromiseSettledResult<unknown>,
    text: string,
    order: "rank" | "activity",
  ): void {
    if (result.status === "rejected") {
      this.groups = new Map();
      this.onChange();
      this.onError?.(result.reason);
      return;
    }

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

    this.groups = newGroups;
    this.seedCards(cards);
    this.onChange();

    if (this.resolvedFilter !== null) {
      this.scheduleTick(this.resolvedFilter, text, order);
    }
  }

  dispose(): void {
    this.abort.abort();
    this.stopTick();
  }
}
