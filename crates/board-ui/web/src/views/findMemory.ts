// What Find PR keeps between two openings of its menu (`FindPrMenu.tsx`).
import type { Access } from "../store/access";
import type { FindMemory } from "./FindPr";
import type { FindState } from "./FindPrMenu";

const watched = new WeakSet<FindMemory>();

/**
 * Results are remembered only until the next access end, also while the menu
 * is closed; the typed query stays. Call as the menu opens, and call the
 * answer as it closes, with the results then on screen.
 */
export function rememberUntilEnd(memory: FindMemory, access: Access): (state: FindState) => void {
  if (!watched.has(memory)) {
    watched.add(memory);
    access.onEnd(() => {
      delete memory.state;
    });
  }
  const opened = access.generation;
  return (state) => {
    memory.state = access.generation === opened && state.phase !== "loading" ? state : { phase: "idle" };
  };
}
