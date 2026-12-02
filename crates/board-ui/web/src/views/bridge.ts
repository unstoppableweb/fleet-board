// Bridges the framework-agnostic BoardStore to Solid: one tick signal per
// column and per card, bumped from the store's batched change notices, so an
// event re-runs only the computations that read the card or column it touched.
import { batch, createSignal, onCleanup, type Accessor, type Setter } from "solid-js";
import type { BoardStore } from "../store/board";

type Tick = [Accessor<number>, Setter<number>];

export interface View {
  /** Read to track board/status/order/membership changes. */
  board(): void;
  /** Read to track the label catalog. */
  labels(): void;
  /** Read to track the task view's list of projects. */
  projects(): void;
  /** Read to track one column's ids, total, paging state. */
  column(status: string): void;
  /** Read to track one card's content and pending flag. */
  card(task: string): void;
}

export function bridge(store: BoardStore): View {
  const tick = (): Tick => createSignal(0, { equals: false });
  const board = tick();
  const labels = tick();
  const projects = tick();
  const columns = new Map<string, Tick>();
  const cards = new Map<string, Tick>();
  const get = (map: Map<string, Tick>, key: string): Tick => {
    let entry = map.get(key);
    if (!entry) {
      entry = tick();
      map.set(key, entry);
    }
    return entry;
  };
  const unsubscribe = store.subscribe((change) => {
    batch(() => {
      if (change.board) board[1](0);
      if (change.labels || change.board) labels[1](0);
      if (change.projects || change.board) projects[1](0);
      for (const id of change.columns) columns.get(id)?.[1](0);
      for (const id of change.cards) cards.get(id)?.[1](0);
      // A board change (reset, reorder) may replace every column and card.
      if (change.board) {
        for (const entry of columns.values()) entry[1](0);
        for (const entry of cards.values()) entry[1](0);
      }
    });
  });
  onCleanup(unsubscribe);
  return {
    board: () => void board[0](),
    labels: () => void labels[0](),
    projects: () => void projects[0](),
    column: (id) => void get(columns, id)[0](),
    card: (id) => void get(cards, id)[0](),
  };
}
