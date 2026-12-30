// The board view's filters over loaded cards (label, project, pull request,
// status category, stale owner) and its activity sort. Framework-agnostic and unit-tested.
import type { ItemCard, ItemId, StatusCategory } from "./api/types";
import { matchesPrFilter, type PrFilter } from "./pullRequests";

/** The categories a client may filter by, in workflow order. */
export const STATUS_CATEGORIES: readonly Exclude<StatusCategory, "unknown">[] = ["backlog", "queued", "active", "review", "blocked", "done"];

export interface CardFilters {
  /** A `lbl_…` id, or "" for any. */
  label: string;
  /** "" for any, "none" for tasks without a project, else a `prj_…` id. */
  project: string;
  /** A parsed PR filter, or null for any. */
  pr: PrFilter | null;
  /** A status category; "" or absent for any. */
  category?: StatusCategory | "";
  /**
   * Only owned cards whose owner was last active more than this many
   * milliseconds ago; absent or 0 for any (manifest feature `item.owner_activity`).
   */
  staleMs?: number;
}

/** The stale filter's choices (milliseconds; 0 is off). */
export const STALE_OPTIONS: ReadonlyArray<{ label: string; ms: number }> = [
  { label: "Off", ms: 0 },
  { label: "1h", ms: 3_600_000 },
  { label: "4h", ms: 4 * 3_600_000 },
  { label: "1d", ms: 24 * 3_600_000 },
];

export function filtersActive(filters: CardFilters): boolean {
  return filters.label !== "" || filters.project !== "" || filters.pr !== null || (filters.category ?? "") !== "" || (filters.staleMs ?? 0) > 0;
}

/**
 * A card's status category: the one the daemon projected onto the card, else
 * (an older daemon) its status's category as the board knows it.
 */
export function cardCategory(card: ItemCard, statusCategory: (status: string) => StatusCategory | undefined): StatusCategory | undefined {
  return card.status_category ?? statusCategory(card.status_id);
}

function ownerLivenessAt(card: ItemCard): number {
  return Math.max(card.owner_active_at ?? -Infinity, card.owner_assigned_at ?? -Infinity);
}

/** Whether the current owner's liveness clock is older than `now - ms`. */
export function isStale(card: ItemCard, ms: number, now: number): boolean {
  const at = ownerLivenessAt(card);
  return card.owner !== undefined && at !== -Infinity && at < now - ms;
}

/**
 * Whether a card passes every active filter; `now` is used by the stale filter
 * only, and `statusCategory` is the fallback for cards without `status_category`.
 */
export function matchesFilters(
  card: ItemCard,
  filters: CardFilters,
  now = Date.now(),
  statusCategory: (status: string) => StatusCategory | undefined = () => undefined,
): boolean {
  if (filters.label !== "" && !(card.labels ?? []).includes(filters.label)) return false;
  if (filters.pr !== null && !matchesPrFilter(card.pull_requests, filters.pr)) return false;
  if (filters.category !== undefined && filters.category !== "" && cardCategory(card, statusCategory) !== filters.category) return false;
  if ((filters.staleMs ?? 0) > 0 && !isStale(card, filters.staleMs ?? 0, now)) return false;
  if (filters.project === "none") return card.project_id === undefined;
  if (filters.project !== "") return card.project_id === filters.project;
  return true;
}

/**
 * A column's ids sorted by owner activity: owned cards stalest first, then
 * unowned ones (and any without an activity time); ties keep the given (rank)
 * order. A new array: the given one is the store's and stays in rank order.
 */
export function sortByActivity(ids: readonly ItemId[], card: (id: ItemId) => ItemCard | undefined): ItemId[] {
  const key = (id: ItemId): number => {
    const c = card(id);
    const at = c?.owner !== undefined ? ownerLivenessAt(c) : -Infinity;
    return at === -Infinity ? Infinity : at;
  };
  const keyed = ids.map((id, index) => ({ id, index, at: key(id) }));
  keyed.sort((a, b) => (a.at === b.at ? a.index - b.index : a.at < b.at ? -1 : 1));
  return keyed.map((entry) => entry.id);
}
