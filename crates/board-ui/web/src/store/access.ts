// The one "access ended" signal of a signed-in client (`ApiClient.access`).
// `end(board)` is a known loss: that board's data is dropped, typed drafts
// included. `end()` is unknown: what was read is not shown and is read again, and
// typed drafts stay. An answer to a read sent before an end is not published
// (`ApiClient.rpc`, and each read that joins several requests).

type Drop = (board: string, agent: string) => void;

/** The maps that live as long as the page, which no view owns (`BoardMap`). */
const kept: Drop[] = [];

export class Access {
  /** Rises at every end. */
  generation = 0;
  private readonly listeners = new Set<(board?: string) => void>();

  constructor(private readonly agent: () => string = () => "") {}

  end(board?: string): void {
    this.generation += 1;
    // First: a listener that reads a kept map finds the board's entries gone.
    if (board) for (const drop of kept) drop(board, this.agent());
    for (const fn of [...this.listeners]) {
      try { fn(board); } catch { /* One listener cannot stop the others. */ }
    }
  }

  onEnd(fn: (board?: string) => void): () => void {
    this.listeners.add(fn);
    return () => void this.listeners.delete(fn);
  }
}

/**
 * Entries kept for the page's life under keys that start `${agent}\n`. `note`
 * records an entry's board; that agent's known loss of the board drops it.
 */
export class BoardMap<V> extends Map<string, V> {
  private readonly boards = new Map<string, string>();

  constructor(dropped?: (value: V) => void) {
    super();
    kept.push((board, agent) => {
      for (const [key, at] of this.boards) {
        if (at !== board || !key.startsWith(`${agent}\n`)) continue;
        this.boards.delete(key);
        const value = this.get(key);
        if (this.delete(key)) dropped?.(value as V);
      }
    });
  }

  note(key: string, board: string | undefined): void {
    if (board) this.boards.set(key, board);
  }
}
