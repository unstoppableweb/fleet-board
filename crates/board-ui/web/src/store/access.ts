// The "access ended" signal of one signed-in client (`ApiClient.access`, also
// on `client.rpc`). Only that client raises it, and only the views of that
// client hear it. `end(board)` is a known loss: that board's data and typed
// drafts are dropped. `end()` is unknown: what was read is not shown until it
// is read again, and typed drafts stay. After either, an answer to a read sent
// before is not published, and an action that makes several requests sends no
// more of them: it took `generation` at its start and checks it before each.

type Drop = (board: string, agent: string) => void;

/** The maps that live as long as the page (`onBoardEnd.ts`): each entry is keyed by its agent. */
export const kept: Drop[] = [];

export class Access {
  /** Rises at every end. */
  generation = 0;
  private readonly listeners = new Set<(board?: string) => void>();

  constructor(private readonly agent: () => string = () => "") {}

  end(board?: string): void {
    this.generation += 1;
    // The kept maps first: a view that reads one then finds the board's entries gone.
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
