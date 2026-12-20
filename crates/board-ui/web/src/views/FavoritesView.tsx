import { createComputed, createMemo, createSignal, onCleanup, Show, untrack } from "solid-js";
import type { ItemCard, ItemKind, ItemQuery } from "../api/types";
import { FavoriteQuery } from "../store/favoriteQuery";
import type { Favorites } from "../store/favorites";
import { categoryOf, type UnifiedBoard, type UnifiedEntry } from "../store/unified";
import { Button } from "../ui/Button";
import type { ListGroup } from "./ListView";
import type { Entry, UnifiedViewProps } from "./UnifiedView";

interface FavoriteContext {
  kind: ItemKind;
  list: () => boolean;
  chosen: () => readonly string[];
  included: () => readonly Entry[];
  loading: () => boolean;
  matches: (board: UnifiedBoard, card: ItemCard) => boolean;
  filtering: () => boolean;
  clear: () => void;
  discover: (board: string, signal: AbortSignal) => void;
}

export function favoriteBoardGroup(board: Pick<Entry, "id" | "store">, name: string, rows: string[], total: number): ListGroup {
  const order = { rows };
  return { id: board.id, category: "unknown", rowCategory: (card) => categoryOf(board.store, card),
    name, rows, rowOrder: () => order, count: `${rows.length}/${total}` };
}

export async function loadFavoriteSource() {
  const { sessionFavorites } = await import("./FavoriteButton");
  return (props: UnifiedViewProps, context: FavoriteContext) =>
    createFavoriteSource(props, context, props.inbox && sessionFavorites(props.inbox));
}

export function createFavoriteSource(props: UnifiedViewProps, context: FavoriteContext, stars: Favorites | null) {
  const kind = context.kind;
  const [order, setOrder] = createSignal("unified");
  const [byBoard, setByBoard] = createSignal(false);
  const grouped = createMemo(() => context.list() && byBoard());
  const [tick, changed] = createSignal(0, { equals: false });
  const boards = createMemo(() => new Map(context.included().map((entry) => [entry.id, entry])));
  const pages = new FavoriteQuery(props.client.rpc, (cards, cursor, signal) => {
    const accepted = new Set<string>();
    const batches = new Map<Entry, ItemCard[]>();
    for (const card of cards) {
      const entry = boards().get(card.board_id);
      if (!entry) {
        if (!context.chosen().length) context.discover(card.board_id, signal);
        continue;
      }
      if (card.kind !== kind) continue;
      let batch = batches.get(entry);
      if (!batch) batches.set(entry, batch = []);
      batch.push(card);
    }
    for (const [entry, batch] of batches) {
      if (!entry.controller.applyForeignCards(batch, cursor)) continue;
      for (const card of batch) {
        const held = entry.store.card(card.id);
        if (held && held.board_id === entry.id && held.version >= card.version) accepted.add(card.id);
      }
    }
    return accepted;
  }, () => changed(0), props.onUnauthorized);
  onCleanup(() => pages.dispose());
  if (stars) onCleanup(stars.observe((ready) => pages.invalidate(ready)));
  createComputed(() => {
    if (context.loading()) return pages.load();
    const ids = [...boards().keys()];
    const chosen = context.chosen();
    const scope = chosen.length ? { boards: chosen.length > 200 ? [...chosen] : ids } : { all_boards: true as const };
    const params: ItemQuery = {
      ...scope, kind, filter: "favorite:me", limit: 50, order: order(), group_by: grouped() ? "board" : "status_category",
    };
    untrack(() => pages.load(params));
  });

  const entryOf = (id: string) => {
    tick();
    const board = pages.locations.get(id);
    return board ? boards().get(board) : undefined;
  };
  const group = (key: string) => (tick(), pages.groups.get(key));
  const rows = createMemo(() => {
    tick();
    const result = new Map<string, UnifiedEntry[]>();
    for (const { key, rows } of pages.groups.values()) {
      const shown: UnifiedEntry[] = [];
      for (const id of rows) {
        const entry = entryOf(id);
        if (!entry) continue;
        entry.view.board();
        entry.view.labels();
        entry.view.card(id);
        const card = entry.store.card(id);
        if (!card || (grouped() ? entry.id : categoryOf(entry.store, card)) !== key || !context.matches(entry, card)) continue;
        shown.push({ id, board: entry });
      }
      result.set(key, shown);
    }
    return result;
  });
  const boardGroups = createMemo((): ListGroup[] | undefined => {
    if (!grouped()) return;
    const list: ListGroup[] = [];
    for (const [id, entries] of rows()) {
      const entry = boards().get(id);
      if (!entry) continue;
      list.push(favoriteBoardGroup(entry, entry.ctx.slug(), entries.map((row) => row.id), group(id)?.total ?? 0));
    }
    return list;
  });
  const controls = () => (
    <>
      <nav class="kind-toggle" aria-label="Item kind" data-testid="kind-toggle">
        <a href="#/favorites" aria-current={kind === "task" ? "page" : undefined} data-kind="task">Tasks</a>
        <a href="#/favorites/projects" aria-current={kind === "project" ? "page" : undefined} data-kind="project">Projects</a>
      </nav>
      <label class="filter">
        <span>Order</span>
        <select value={order()} onChange={(event) => setOrder(event.currentTarget.value)}>
          <option value="unified">Priority</option>
          <option value="updated_desc">Recent activity</option>
        </select>
      </label>
      <Show when={context.list()}>
        <label class="filter">
          <span>Group by</span>
          <select value={byBoard() ? "board" : "status_category"} onChange={(event) => setByBoard(event.currentTarget.value === "board")}>
            <option value="status_category">Status category</option>
            <option value="board">Board</option>
          </select>
        </label>
      </Show>
    </>
  );
  const error = () => <p class="notice error" role="alert">Could not load favorites. <Button variant="link" onClick={() => pages.invalidate()}>Retry</Button></p>;
  const loading = () => <p class="muted unified-loading" role="status">Loading…</p>;
  const truncated = () => <p class="notice" role="status">Some groups are not shown. Select fewer boards.</p>;
  const empty = () => (
    <p class="notice" role="status">
      <Show when={context.filtering() || context.chosen().length} fallback="No favorites yet.">
        No matches. <Button variant="link" onClick={context.clear}>Clear filters</Button>
      </Show>
    </p>
  );
  const notice = createMemo(() => {
    tick();
    if (pages.failed) return error;
    if (pages.loading) return loading;
    if (pages.truncated) return truncated;
    if (![...rows().values()].some((group) => group.length)) return empty;
  });
  return { pages, entryOf, group, rows, grouped, boardGroups, controls, feedback: () => notice()?.() };
}
