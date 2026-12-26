// The item pickers' search: `find_items { title }` pages,
// followed until enough matches are found or a bound is reached. The
// daemon's title search reads a bounded number of rows per request, so a
// page can be empty, or hold only matches the caller excludes, while later
// pages still match: one page is never taken as "no matches". Other boards'
// slugs are resolved before the rows are named (`board#n`, never an id).
// Framework-agnostic.
import type { ItemCard, ItemKind, PageToken, Rpc } from "../api/types";
import { observeItems } from "../store/observeBoards";

export interface ItemSearchOptions {
  /** The board whose matches come first (its id or slug). */
  preferBoard: string;
  kind?: ItemKind;
  /** Matches never offered (the item itself, items already linked). */
  exclude?: (card: ItemCard) => boolean;
  /** How many matches to collect. */
  want: number;
  /** At most this many requests per search. */
  maxPages: number;
  /** A board's slug when the caller knows it. */
  slugOf: (boardId: string) => string | undefined;
  /** A newer search has started: stop paging. */
  stale?: () => boolean;
}

export interface ItemSearchResult {
  items: ItemCard[];
  /** The search stopped at its bound with more pages to read: "no matches" is not final. */
  more: boolean;
  /** Slugs read for boards the caller did not know. */
  slugs: ReadonlyMap<string, string>;
}

export async function searchItems(rpc: Rpc, text: string, o: ItemSearchOptions): Promise<ItemSearchResult> {
  const items: ItemCard[] = [];
  let after: PageToken | undefined;
  let pages = 0;
  do {
    const page = await rpc("find_items", { title: text, prefer_board: o.preferBoard, ...(o.kind ? { kind: o.kind } : {}), limit: o.want, ...(after ? { after } : {}) });
    pages += 1;
    for (const card of page.items) if (items.length < o.want && !(o.exclude?.(card) ?? false)) items.push(card);
    after = page.next;
  } while (after !== undefined && items.length < o.want && pages < o.maxPages && !(o.stale?.() ?? false));
  const slugs = new Map<string, string>();
  const unknown = new Set(items.map((card) => card.board_id).filter((id) => o.slugOf(id) === undefined));
  await Promise.all(
    [...unknown].map((id) =>
      rpc("get_board", { board: id }).then(
        (answer) => void slugs.set(id, answer.board.slug),
        // Unreadable: the row is named by the board's id.
        () => undefined,
      ),
    ),
  );
  if (!o.stale?.()) observeItems(rpc, items);
  return { items, more: after !== undefined && items.length < o.want, slugs };
}
