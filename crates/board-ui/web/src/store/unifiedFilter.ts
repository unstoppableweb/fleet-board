// Server-side filter controller for the unified view, sharing the grouped
// query engine with `boardFilter.ts`.
import type { Cursor, ItemCard, QueryItemsParams, Rpc } from "../api/types";
import type { PrFilter } from "../pullRequests";
import { GROUP_FILTER_LIMIT, GroupedFilterController } from "./boardFilter";
import { UNIFIED_CATEGORIES } from "./unified";

/** Board scope for a unified query: all readable boards, or an explicit set. */
export type UnifiedScope = { all_boards: true } | { boards: string[] };

/** The unified view's structured filter state. */
export interface UnifiedFilterState {
  mine: boolean;
  status: string;
  /** Resolved status name when `status` names one board's status (`boardId:statusId`). */
  statusName?: string;
  priority: string;
  labelName: string;
  prFilter: PrFilter | null;
  staleMs: number;
}

/**
 * Converts the unified view's structured filters and `q` into a server
 * filter expression string.
 */
export function unifiedFiltersToServerText(
  state: UnifiedFilterState,
  q: string,
): string {
  const parts: string[] = [];
  if (state.mine) parts.push("owner:@me");
  if (state.priority) parts.push(`priority:${state.priority}`);
  if (state.status) {
    if ((UNIFIED_CATEGORIES as readonly string[]).includes(state.status)) {
      parts.push(`status-category:${state.status}`);
    } else if (state.statusName) {
      parts.push(`status:${JSON.stringify(state.statusName)}`);
    }
  }
  if (state.labelName) parts.push(`label:${JSON.stringify(state.labelName)}`);
  if (state.prFilter?.kind === "pr") parts.push(`pr:${state.prFilter.ref.canonical}`);
  else if (state.prFilter?.kind === "repo") parts.push(`repo:${state.prFilter.repo.canonical}`);
  const ms = state.staleMs ?? 0;
  if (ms > 0) parts.push(`stale:${ms >= 86_400_000 ? "1d" : ms >= 14_400_000 ? "4h" : "1h"}`);
  const trimmed = q.trim();
  if (trimmed) {
    parts.push(/[:"()\\<>]|^\s*-|\bOR\b/.test(trimmed) ? `title:${JSON.stringify(trimmed)}` : trimmed);
  }
  return parts.join(" ");
}

/**
 * Runs `query_items` grouped by `status_category` in unified order across
 * all readable boards or a selected board subset.
 */
export class UnifiedFilterController extends GroupedFilterController {
  private currentScope: UnifiedScope = { all_boards: true };

  constructor(
    rpc: Rpc,
    seedCards: (cards: readonly ItemCard[], cursor: Cursor) => void,
    onChange: () => void,
    onNotice?: (message: string) => void,
  ) {
    super(rpc, seedCards, onChange, onNotice);
  }

  protected acceptsBoard(board: string | undefined): boolean {
    if (!board) return false;
    return "all_boards" in this.currentScope || this.currentScope.boards.includes(board);
  }

  protected parseScope(): { all_boards: true } | { boards: string[] } {
    return "all_boards" in this.currentScope
      ? { all_boards: true }
      : { boards: this.currentScope.boards };
  }

  protected queryParams(filter: string, extra?: { group?: string; after?: string }): QueryItemsParams {
    const common = {
      kind: "task" as const,
      filter,
      order: "unified" as const,
      group_by: "status_category" as const,
      limit: GROUP_FILTER_LIMIT,
      ...extra,
    };
    return "all_boards" in this.currentScope
      ? { ...common, all_boards: true }
      : { ...common, boards: this.currentScope.boards };
  }

  async setFilter(text: string, scope: UnifiedScope): Promise<void> {
    // An explicit empty board set cannot be sent to query_items/parse_filter.
    const effective = "boards" in scope && scope.boards.length === 0 ? "" : text;
    const scopeKey = "all_boards" in scope ? "all" : [...scope.boards].sort().join(",");
    const prevKey = "all_boards" in this.currentScope ? "all" : [...this.currentScope.boards].sort().join(",");
    if (effective === this.currentFilter && scopeKey === prevKey) return;
    this.currentScope = scope;
    await this.resetFilter(effective);
  }
}
