// Board slugs by id for naming tasks on other boards (phase 16 relations:
// a card's "Duplicate of other#7" chip, the panel's related tasks). Each
// unknown board is read once (`get_board`); until it answers, or if it
// cannot be read, callers name the board by its id. A slug read here can go
// stale when that board is renamed, so links to its tasks use the board's
// id (the route accepts it, and the board view then shows the current slug).
// Reactive: a Solid computation reading a slug re-runs when it arrives.
import { createSignal } from "solid-js";
import type { Rpc } from "../api/types";

export type BoardSlugs = (board: string) => string | undefined;

export function createBoardSlugs(rpc: Rpc, own: () => { id: string; slug: string } | null): BoardSlugs {
  const [tick, setTick] = createSignal(0);
  const slugs = new Map<string, string>();
  const asked = new Set<string>();
  return (board) => {
    const current = own();
    if (current?.id === board) return current.slug;
    tick();
    const slug = slugs.get(board);
    if (slug === undefined && !asked.has(board)) {
      asked.add(board);
      rpc("get_board", { board }).then(
        (info) => {
          slugs.set(board, info.board.slug);
          setTick((n) => n + 1);
        },
        () => undefined,
      );
    }
    return slug;
  };
}
