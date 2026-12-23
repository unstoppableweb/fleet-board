// The gate of a view that shows what it read (`WaitingSection.tsx`).
import { createSignal, onCleanup } from "solid-js";
import type { Access } from "../store/access";

/**
 * The key for a keyed `Show` around a view of read data: 0 from an end that
 * concerns it (its board's, or one that names no board) until `reads` has
 * moved, then a new key, so the view is built again from the new read. Typed
 * drafts live outside the keyed view. `ended` runs at each such end.
 */
export function createReadKey(access: Access, board: () => string | undefined, reads: () => number, ended: (named: string | undefined) => void): () => number {
  const [last, setLast] = createSignal({ ends: 1, reads: -1 });
  onCleanup(access.onEnd((named) => {
    if (named !== undefined && named !== board()) return;
    setLast({ ends: last().ends + 1, reads: reads() });
    ended(named);
  }));
  return () => (reads() > last().reads ? last().ends : 0);
}
