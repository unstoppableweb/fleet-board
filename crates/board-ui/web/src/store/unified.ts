// The unified view's model (owner request): every readable board's tasks in
// six status-category columns. Each board keeps its own BoardController and
// BoardStore (the board view's reconciliation, paging and windowing, per
// board); this module only merges them, framework-agnostic and pure.
//
// - A card sits in the column of its status's category, and keeps its own
//   board's status (the card shows that status's name when it differs).
// - Order within a column: priority (urgent first), then the board (by slug,
//   bytewise, as `list_boards` gives them, then id), then the card's status
//   position and rank, then its id: the daemon's `get_unified_column` order.
//   Rank is per board, so a column is never reordered by hand.
// - With the manifest feature `board.unified_column`, a column shows the held
//   cards up to the last card of the server pages loaded so far (`through`),
//   so the order is exact across boards however little is loaded (Linear's
//   cross-team views order on the server too). An older daemon falls back to
//   ordering the cards each board's own pages have loaded.
// - A drop on another category moves the card to its board's first status
//   (by position) in that category, at the bottom; a board with no such
//   status refuses the drop.
import type { Cursor, ItemCard, ItemId, PageToken, Paged, Priority, Status, StatusCategory } from "../api/types";
import { egressText } from "../egress";
import { cardCategory } from "../filters";
import { unifiedItemHash, withQuery } from "../route";
import type { BoardStore } from "./board";

/** The unified columns, in workflow order. */
export const UNIFIED_CATEGORIES: readonly Exclude<StatusCategory, "unknown">[] = ["backlog", "queued", "active", "review", "blocked", "done"];

/** A category's column title. */
export const CATEGORY_LABEL: Record<Exclude<StatusCategory, "unknown">, string> = {
  backlog: "Backlog",
  queued: "Queued",
  active: "Active",
  review: "Review",
  blocked: "Blocked",
  done: "Done",
};

const PRIORITY_ORDER: Record<Priority, number> = { urgent: 0, high: 1, medium: 2, low: 3, none: 4, unknown: 5 };

/** One board in the unified view: its place in the boards' order and its store. */
export interface UnifiedBoard {
  id: string;
  slug: string;
  name: string;
  order: number;
  store: BoardStore;
}

/** A card in a unified column: the board it belongs to and its id. */
export interface UnifiedEntry {
  board: UnifiedBoard;
  id: ItemId;
}

/** A card's category, as the board view's category filter reads it. */
export function categoryOf(store: BoardStore, card: ItemCard): StatusCategory | undefined {
  return cardCategory(card, (status) => store.status(status)?.category);
}

/**
 * The status a drop on `category` moves a card of this board to: the board's
 * first status in that category by position, never its Duplicate status;
 * undefined when the board has none.
 */
export function targetStatus(store: BoardStore, category: StatusCategory): Status | undefined {
  let best: Status | undefined;
  for (const status of store.statuses()) {
    if (status.category !== category || status.role === "duplicate") continue;
    if (best === undefined || status.position < best.position) best = status;
  }
  return best;
}

/**
 * The status name a card shows in the unified view: its own status's, when
 * that differs from its column's title.
 */
export function statusNote(store: BoardStore, card: ItemCard): string | undefined {
  const status = store.status(card.status_id);
  const category = categoryOf(store, card);
  if (status === undefined || category === undefined || category === "unknown") return undefined;
  return status.name.trim().toLowerCase() === CATEGORY_LABEL[category].toLowerCase() ? undefined : status.name;
}

/** A card's place in the unified order, compared field by field. */
export interface UnifiedKey {
  /** Priority, urgent first (0) and unknown last. */
  priority: number;
  /** The board's current slug. */
  slug: string;
  board: string;
  /** The status's position on its board. */
  position: number;
  status: string;
  rank: string;
  id: string;
}

/** The board's current slug (a rename moves its cards in the order). */
export function boardSlug(board: UnifiedBoard): string {
  return board.store.board()?.slug ?? board.slug;
}

/** `card`'s unified key on `board`, undefined while its status is unknown. */
export function keyOf(board: UnifiedBoard, card: ItemCard): UnifiedKey | undefined {
  const status = board.store.status(card.status_id);
  if (status === undefined) return undefined;
  return {
    priority: PRIORITY_ORDER[card.priority] ?? PRIORITY_ORDER.unknown,
    slug: boardSlug(board),
    board: board.id,
    position: status.position,
    status: status.id,
    rank: card.rank,
    id: card.id,
  };
}

/** The unified order: priority, board slug and id, status position and id, rank, id. */
export function compareKeys(a: UnifiedKey, b: UnifiedKey): number {
  return (
    a.priority - b.priority ||
    compare(a.slug, b.slug) ||
    compare(a.board, b.board) ||
    a.position - b.position ||
    compare(a.status, b.status) ||
    compare(a.rank, b.rank) ||
    compare(a.id, b.id)
  );
}

/**
 * How a column picks its cards: `loaded` orders what each board's own pages
 * loaded (an older daemon); `server` shows every held card up to `through`,
 * the last card of the server pages so far (`null`: none loaded yet, so
 * nothing; `undefined`: the last page is loaded, so every held card).
 */
export type ColumnSource = { kind: "loaded" } | { kind: "server"; through: UnifiedKey | null | undefined };

/**
 * A unified column: the cards of every included board whose status is in
 * `category`, that pass `matches`, in the unified order.
 */
export function unifiedColumn(
  boards: readonly UnifiedBoard[],
  category: StatusCategory,
  matches: (board: UnifiedBoard, card: ItemCard) => boolean = () => true,
  source: ColumnSource = { kind: "loaded" },
): UnifiedEntry[] {
  const through = source.kind === "server" ? source.through : undefined;
  if (through === null) return [];
  const keyed: Array<{ entry: UnifiedEntry; key: UnifiedKey }> = [];
  for (const board of boards) {
    for (const status of board.store.statuses()) {
      if (status.category !== category) continue;
      const ids = source.kind === "server" ? board.store.heldIds(status.id) : board.store.columnIds(status.id);
      for (const id of ids) {
        const card = board.store.card(id);
        if (card === undefined || categoryOf(board.store, card) !== category || !matches(board, card)) continue;
        // A held rank marked stale (a re-rank, a move conflict) still shows:
        // a `column_reranked` reloads the category's pages, which bring the
        // fresh ranks (`applyHeldCard`), and a conflict changed no other rank.
        const key = keyOf(board, card);
        if (key === undefined || (through !== undefined && compareKeys(key, through) > 0)) continue;
        keyed.push({ entry: { board, id }, key });
      }
    }
  }
  keyed.sort((a, b) => compareKeys(a.key, b.key));
  return keyed.map((key) => key.entry);
}

/** The server pages one unified column has loaded (feature `board.unified_column`). */
export interface ServerColumn {
  /** Bumped by every reset: an answer for an older generation is dropped. */
  generation: number;
  /** See `ColumnSource`. */
  through: UnifiedKey | null | undefined;
  next: PageToken | undefined;
  loading: boolean;
  failed: boolean;
}

export function newServerColumn(generation = 0): ServerColumn {
  return { generation, through: null, next: undefined, loading: false, failed: false };
}

/** Whether the column has (or, before its first page, may have) more pages. */
export function serverHasMore(column: ServerColumn): boolean {
  return column.through === null || column.next !== undefined;
}

/**
 * Applies one server page to `column` (an answer for its current
 * generation): hands each card to its board (`merge`, which says whether the
 * board took it; a board not shown, or not loaded, does not), then moves
 * `through` to the last card a shown board took. A page without one keeps
 * `through`: the cards between belong to boards that are not shown.
 */
export function applyServerPage(
  column: ServerColumn,
  page: Paged<ItemCard>,
  boardOf: (id: string) => UnifiedBoard | undefined,
  merge: (board: UnifiedBoard, cards: ItemCard[], cursor: Cursor) => boolean,
): void {
  const byBoard = new Map<UnifiedBoard, ItemCard[]>();
  const order: ItemCard[] = [];
  for (const card of page.items) {
    const board = boardOf(card.board_id);
    if (board === undefined) continue;
    let cards = byBoard.get(board);
    if (cards === undefined) byBoard.set(board, (cards = []));
    cards.push(card);
    order.push(card);
  }
  const taken = new Set<UnifiedBoard>();
  for (const [board, cards] of byBoard) if (merge(board, cards, page.cursor)) taken.add(board);
  column.loading = false;
  column.failed = false;
  column.next = page.next;
  if (page.next === undefined) {
    column.through = undefined;
    return;
  }
  for (let index = order.length - 1; index >= 0; index -= 1) {
    const card = order[index];
    const board = card === undefined ? undefined : boardOf(card.board_id);
    if (card === undefined || board === undefined || !taken.has(board)) continue;
    const key = keyOf(board, card);
    if (key === undefined) continue;
    column.through = key;
    return;
  }
  // No shown board's card on this page: `through` stays where it was.
}

/** The included boards' statuses in `category` whose columns have more pages to load. */
export function statusesWithMore(boards: readonly UnifiedBoard[], category: StatusCategory): Array<{ board: UnifiedBoard; status: Status }> {
  const out: Array<{ board: UnifiedBoard; status: Status }> = [];
  for (const board of boards) {
    for (const status of board.store.statuses()) {
      if (status.category === category && board.store.hasMore(status.id)) out.push({ board, status });
    }
  }
  return out;
}

/** Builds a unified task row link with the search text redacted and the final link filtered through egress. */
export function unifiedRowHref(slug: string, number: number, query: string): string {
  return egressText(withQuery(unifiedItemHash(slug, number), egressText(query)));
}

/**
 * Board statuses in `category` that should advance on a fallback paging step.
 * Each status uses its own stale, loading and error guards so one blocked
 * board does not stall healthy boards in the same category.
 */
export function fallbackPageTargets(
  boards: readonly UnifiedBoard[],
  category: StatusCategory,
  manual: boolean,
): Array<{ board: UnifiedBoard; status: Status }> {
  const out: Array<{ board: UnifiedBoard; status: Status }> = [];
  for (const { board, status } of statusesWithMore(boards, category)) {
    const { store } = board;
    if (store.isStale(status.id) || store.isLoading(status.id)) continue;
    if (store.pageError(status.id) && !manual) continue;
    out.push({ board, status });
  }
  return out;
}

/**
 * Board statuses in `category` that hit a transient page failure and wait to
 * resume after backoff.
 */
export function fallbackRetryTargets(
  boards: readonly UnifiedBoard[],
  category: StatusCategory,
): Array<{ board: UnifiedBoard; status: Status }> {
  const out: Array<{ board: UnifiedBoard; status: Status }> = [];
  for (const { board, status } of statusesWithMore(boards, category)) {
    const { store } = board;
    if (!store.isStale(status.id) && !store.isLoading(status.id) && !store.pageError(status.id) && store.failures(status.id) > 0) {
      out.push({ board, status });
    }
  }
  return out;
}

function compare(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}
