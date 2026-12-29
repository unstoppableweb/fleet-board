import type { JSX } from "solid-js";
import type { ItemCard, ItemKind, Rpc, StatusId } from "../api/types";
import type { BoardController } from "../store/controller";
import type { BoardStore } from "../store/board";
import type { View } from "./bridge";
import type { PresenceUi } from "./Presence";
import type { BoardSlugs } from "./boardSlugs";

/** Height of one card row: `--card-h` (6.25rem) plus the 8 px gap (108 px at a 16 px root). */
export const ROW = 108;
export const rowHeight = (): number =>
  typeof getComputedStyle === "undefined"
    ? ROW
    : Math.round((parseFloat(getComputedStyle(document.documentElement).fontSize) || 16) * 6.25) + 8;
export const OVERSCAN = 6;
/** Fetch the next page when the window is this many rows from the loaded end. */
export const PREFETCH = 20;

/** CSS hex colors only: label and status colors are agent-written. */
export const HEX = /^#(?:[0-9a-fA-F]{3,4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/;

export interface BoardCtx {
  controller: BoardController;
  store: BoardStore;
  view: View;
  kind: ItemKind;
  selfJoinAllowed: boolean;
  unavailable?(): boolean;
  /** The session's presence (manifest feature `presence`), null without. */
  presence: PresenceUi | null;
  slug(): string;
  /** Another board's slug, once read (a card's cross-board "Duplicate of" chip). */
  boardSlug: BoardSlugs;
  /** The item being dragged, kept rendered even outside its column's window. */
  dragging(): string | null;
  /** Whether a label, project, PR or stale filter is active (tracked). */
  filtering(): boolean;
  /** Whether active filters hide every card across all columns (view-level empty state shown). */
  allEmpty?(): boolean;
  /** Whether the columns are sorted by owner activity instead of rank (tracked). */
  sortedByActivity(): boolean;
  /**
   * A column's shown ids, in order: the loaded ids, narrowed by the active
   * filters and, with the activity sort, stalest owner first. Filters and
   * the sort apply to loaded cards; the column keeps paging while too few
   * match to fill its window.
   */
  ids(status: StatusId): readonly string[];
  /** Opens the create form with `status` preset (a column's "+"). */
  create(status: StatusId): void;
  /** Opens the quick priority picker for a card under `anchor` (its icon; `p` on the focused card). */
  pickPriority(id: string, anchor: HTMLElement): void;
  /** The card's board RPC, for the property pickers' writes. */
  rpc: Rpc;
  /** The signed-in agent's id ("Assign to me"), null when signed out. */
  self: string | null;
  /** A toast in the view (a refused pick). */
  notify(text: string): void;
  /** The unified view: the card's board chip (its slug; the board's name on hover), in place of the ref's slug. */
  boardChip?: { slug: () => string; name: () => string; mark: () => JSX.Element };
  /** The unified view: the card's own status name, when it differs from its column's title. */
  statusNote?: (card: ItemCard) => string | undefined;
  /** The daemon supports title search (manifest feature `item.title_search`). */
  titleSearch?: boolean;
  /**
   * When a server-side filter query is active: whether that query has more
   * results beyond the first page. Returns `undefined` when no server filter
   * is active (fall back to `store.hasMore`).
   */
  filterHasMore?(status: StatusId): boolean | undefined;
  /**
   * When a server-side filter query is active and results have loaded: the
   * server-reported total for the status group. Returns `undefined` when no
   * server filter is active or results are not yet loaded (fall back to
   * `store.total`).
   */
  filterTotal?(status: StatusId): number | undefined;
  /**
   * When a server-side filter query is active: loads the next page for the
   * given status group. Pass `force` to retry after a paging error.
   */
  loadMoreFiltered?(status: StatusId, force?: boolean): void;
  /** Per-group paging error when server-filter pagination fails. */
  filterGroupError?(status: StatusId): string | undefined;
  /** Error from the most recent server-filter query (first load or background refresh). */
  filterError?(): string | null;
  /** True while the initial filter query or the given group's next page loads. */
  filterLoading?(status?: StatusId): boolean;
}
