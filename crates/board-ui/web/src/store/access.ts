// The one "access ended" signal of a signed-in client (`ApiClient.access`).
// `end(board)` is a known loss: that board's data is dropped, typed drafts
// included. `end()` is unknown: what was read is not shown and is read again, and
// typed drafts stay. An answer to a read sent before an end is not published
// (`ApiClient.rpc`, and each read that joins several requests).

type Listener = (board?: string, agent?: string) => void;

/** One list for the page: one session client lives on it at a time. */
const listeners = new Set<Listener>();

/** Calls `fn` at every end, until the returned function runs. */
export function onEnd(fn: Listener): () => void {
  listeners.add(fn);
  return () => void listeners.delete(fn);
}

export class Access {
  /** Rises at every end. */
  generation = 0;

  constructor(private readonly agent: () => string = () => "") {}

  end(board?: string): void {
    this.generation += 1;
    for (const fn of [...listeners]) {
      try { fn(board, this.agent()); } catch { /* One listener cannot stop the others. */ }
    }
  }
}
