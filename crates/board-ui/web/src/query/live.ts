// Live membership's re-query rules: a list over a filter
// stays current from the event stream. Card-evaluable conditions are decided
// locally (evaluate.ts); a filter with server-only conditions, or one whose
// names may resolve differently after a catalog change, re-queries the
// affected group on the events listed here, and on a clock tick (at most once
// a minute) when time or presence moves its answer.
import { conditions, type FilterField, type ResolvedFilter } from "./filter";

/** The longest a time- or presence-driven list may go without a re-query. */
export const TICK_MS = 60_000;

const ITEM_CHANGES = ["item_created", "item_updated", "item_moved", "item_board_changed"];
const OWNER_CHANGES = ["owner_changed", "owner_activity", "item_claimed", "item_released"];
/** Events that can change what a card-evaluable condition decides. */
export const CARD_CHANGES = [
  ...ITEM_CHANGES,
  "owner_changed",
  "item_claimed",
  "item_released",
  "relations_changed",
  "subscribers_changed",
  "attachment_added",
  "attachment_removed",
  "item_counters",
];

/** Events that change what a server-only field decides. */
const SERVER_TRIGGERS: Partial<Record<FilterField, readonly string[]>> = {
  // An item moved in from another board is new to a board-scoped list.
  title: ["item_created", "item_updated", "item_board_changed"],
  mentioned: ["item_created", "item_updated", "item_board_changed", "comment_added"],
  favorite: ["favorites_changed"],
  stale: OWNER_CHANGES,
  owner_state: OWNER_CHANGES,
  created: ITEM_CHANGES,
  updated: ITEM_CHANGES,
  status_changed: ITEM_CHANGES,
  completed: ITEM_CHANGES,
};

/** Catalog events after which a name may resolve to other ids. */
const CATALOG_TRIGGERS: Partial<Record<FilterField, readonly string[]>> = {
  status: ["status_created", "status_updated", "status_deleted"],
  label: ["label_created", "label_updated", "label_deleted"],
  board: ["board_created", "board_updated", "board_deleted"],
};

/** Whether every condition is decided from cards alone (no re-query on item events). */
export function cardDecides(filter: ResolvedFilter): boolean {
  return conditions(filter).every((condition) => condition.class === "card");
}

/** Whether an event of `kind` should make a list over `filter` query the daemon again. */
export function requeryOn(filter: ResolvedFilter, kind: string): boolean {
  const all = conditions(filter);
  // With a server-only condition the card can't decide the filter, so a
  // change to a card-evaluable condition needs the daemon too.
  if (CARD_CHANGES.includes(kind) && all.some((condition) => condition.class === "server")) return true;
  return all.some(
    (condition) =>
      (condition.class === "server" && (SERVER_TRIGGERS[condition.field] ?? []).includes(kind)) ||
      (CATALOG_TRIGGERS[condition.field] ?? []).includes(kind),
  );
}

/** How often a list over `filter` re-queries on its own: `TICK_MS` when time or presence moves its answer (`due:overdue` and `due:soon` change at the reader's midnight), else `null`. */
export function tickMs(filter: ResolvedFilter): number | null {
  const ticking = conditions(filter).some(
    (condition) => condition.class === "server" && ["created", "updated", "status_changed", "completed", "due", "stale", "owner_state"].includes(condition.field),
  );
  return ticking ? TICK_MS : null;
}
