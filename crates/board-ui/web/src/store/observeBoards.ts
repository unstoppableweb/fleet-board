import { shownBoards } from "../accessEnd";
import type { BoardId, Rpc } from "../api/types";

export function observeBoards<T extends { id: BoardId }>(rpc: Rpc, boards: T[]): T[] {
  const shown = shownBoards.get(rpc);
  if (shown) for (const { id } of boards) shown.add(id);
  return boards;
}

export function observeItems<T extends readonly { board_id: BoardId }[]>(rpc: Rpc, items: T): T {
  const shown = shownBoards.get(rpc);
  if (shown) for (const { board_id } of items) shown.add(board_id);
  return items;
}
