// Task relations (phase 16): defensive decoders for the related items that
// `get_item`, `relations_changed`, `ItemChange::Relations` and the write
// results carry, shared by the item store (panel chunk) and the history rows
// (activity chunk). A malformed entry is skipped, never thrown; an unknown
// relation kind reads as `unknown`.
import type { ClearedRelation, ItemCard, Relation, RelationKind, RelatedItem, StatusCategory } from "./api/types";

const CATEGORIES: ReadonlySet<string> = new Set(["backlog", "queued", "active", "review", "blocked", "done"]);
const KINDS: ReadonlySet<string> = new Set(["duplicates", "duplicated_by", "related"]);

function record(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value) ? (value as Record<string, unknown>) : {};
}

export function readRelatedItem(value: unknown): RelatedItem | undefined {
  const v = record(value);
  if (typeof v.id !== "string" || typeof v.board_id !== "string" || typeof v.number !== "number" || typeof v.title !== "string") return undefined;
  const item: RelatedItem = { id: v.id, board_id: v.board_id, number: v.number, title: v.title };
  if (typeof v.status_category === "string") item.status_category = (CATEGORIES.has(v.status_category) ? v.status_category : "unknown") as StatusCategory;
  return item;
}

export function readRelation(value: unknown): Relation | undefined {
  const v = record(value);
  const item = readRelatedItem(v.item);
  if (item === undefined || typeof v.kind !== "string") return undefined;
  return { kind: (KINDS.has(v.kind) ? v.kind : "unknown") as RelationKind, item };
}

export function readList<T>(value: unknown, read: (v: unknown) => T | undefined): T[] {
  if (!Array.isArray(value)) return [];
  const out: T[] = [];
  for (const entry of value) {
    const item = read(entry);
    if (item !== undefined) out.push(item);
  }
  return out;
}

/** A repointed dependency entry: `{dependent, to}`, or a bare related item (the dependent). */
export function readRepointed(value: unknown): RelatedItem | undefined {
  return readRelatedItem(record(value).dependent) ?? readRelatedItem(value);
}

/** A move, claim or release result's `cleared_relation`, when it carries a readable one. */
export function readClearedRelation(value: unknown): ClearedRelation | undefined {
  const v = record(value);
  const canonical = readRelatedItem(v.canonical);
  if (canonical === undefined) return undefined;
  return { canonical, repointed: readList(v.repointed, readRepointed) };
}

/** A card as a related item (a write result names the canonical by its card). */
export function relatedOf(card: ItemCard): RelatedItem {
  const item: RelatedItem = { id: card.id, board_id: card.board_id, number: card.number, title: card.title };
  if (card.status_category !== undefined) item.status_category = card.status_category;
  return item;
}

/**
 * How a related item is named: `#7` on this board, `slug#7` on another
 * (its board's slug when known, else "another board").
 */
export function relatedRef(item: { board_id: string; number: number }, board: string, slug: (board: string) => string | undefined): string {
  if (item.board_id === board) return `#${item.number}`;
  const other = slug(item.board_id);
  return other === undefined ? `#${item.number} (another board)` : `${other}#${item.number}`;
}

export function panelItemRefs(slug: string, number: number, addressBoard?: string): { label: string; address: string } {
  return { label: `${slug}#${number}`, address: `${addressBoard ?? slug}#${number}` };
}

export function pickedTaskRef(ref: string, card: Pick<ItemCard, "board_id" | "number"> | undefined, boardId: string, addressBoard?: string): string {
  if (addressBoard === undefined || card === undefined) return ref;
  return card.board_id === boardId ? `#${card.number}` : `${card.board_id}#${card.number}`;
}

export function relationMembershipRefusal(shown: string, action: "relate" | "duplicate"): string {
  const hash = shown.indexOf("#");
  const board = hash > 0 ? shown.slice(0, hash) : "the other board";
  return `Join ${board} to ${action === "relate" ? "relate its tasks" : "mark a duplicate of its task"}.`;
}

/** A task typed in the pickers: `#12` or `12` (this board), `board#12` (any board). */
export interface TypedTask {
  /** The item ref sent: `<board-slug>#12`. */
  ref: string;
  /** The board slug typed, or null for this board. */
  board: string | null;
  number: number;
}

export function parseTask(input: string, slug: string, addressBoard = slug): TypedTask | null {
  const match = /^(?:([^\s#]+)#)?#?(\d{1,15})$/.exec(input.trim());
  if (match === null) return null;
  const number = Number(match[2]);
  if (!Number.isSafeInteger(number) || number <= 0) return null;
  const board = match[1] === undefined || match[1] === slug || match[1] === addressBoard ? null : match[1];
  return { ref: `${board ?? addressBoard}#${number}`, board, number };
}

/**
 * Why "Mark as duplicate of…" with "Move dependents to the canonical task"
 * is refused before it is sent, or null when it may be sent: moving the
 * dependents to another board's task needs the daemon's
 * `task.cross_board_dependencies` (`crossBoard`); without it dependencies
 * stay on one board.
 */
export function repointRefusal(typed: TypedTask, repoint: boolean, crossBoard: boolean): string | null {
  if (repoint && typed.board !== null && !crossBoard) {
    return "Dependencies stay on one board: clear “Move dependents to the canonical task” to mark a duplicate of a task on another board.";
  }
  return null;
}
