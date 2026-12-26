// Board slugs by id for naming tasks on other boards (phase 16 relations:
// a card's "Duplicate of other#7" chip, the panel's related tasks). Each
// unknown board is read once (`get_board`); until it answers, or if it
// cannot be read, callers name the board by its id. A slug read here can go
// stale when that board is renamed, so links to its tasks use the board's
// id (the route accepts it, and the board view then shows the current slug).
// Reactive: a Solid computation reading a slug re-runs when it arrives.
import { createSignal } from "solid-js";
import type { BoardSummary, Rpc } from "../api/types";

export type BoardSlugs = ((board: string, field?: "slug" | "name") => string | undefined) & { identity?: (id: string) => Pick<BoardSummary, "id" | "slug" | "name" | "icon" | "color"> | undefined };

export function createBoardSlugs(rpc: Rpc, own: () => { id: string; slug: string; name?: string } | null): BoardSlugs {
  const [tick, setTick] = createSignal(0);
  const slugs = new Map<string, BoardSummary>();
  const asked = new Set<string>();
  const slugOf: BoardSlugs = (board, field = "slug") => {
    const current = own();
    if (current?.id === board) return current[field];
    tick();
    const slug = slugs.get(board)?.[field];
    if (field === "slug" && slug === undefined && !asked.has(board)) {
      asked.add(board);
      rpc("get_board", { board }).then(
        (info) => {
          slugs.set(board, info.board);
          setTick((n) => n + 1);
        },
        () => undefined,
      );
    }
    return slug;
  };
  return Object.assign(slugOf, { identity: (id: string) => (slugOf(id), slugs.get(id)) });
}
