// Per-key resources a view opens on demand (a board's controller, its store
// bridge, its stream listeners), each in its own reactive root: dropping one
// runs its cleanups, so nothing the view keeps still holds it.
import { createRoot, runWithOwner, type Owner } from "solid-js";

export class Entries<T> {
  private readonly roots = new Map<string, { value: T; dispose: () => void }>();

  /** `owner`: the view's owner, for context; it does not own the entries (`dropAll` does). */
  constructor(private readonly owner: Owner | null) {}

  get(id: string): T | undefined {
    return this.roots.get(id)?.value;
  }

  keys(): IterableIterator<string> {
    return this.roots.keys();
  }

  values(): T[] {
    return [...this.roots.values()].map((root) => root.value);
  }

  get size(): number {
    return this.roots.size;
  }

  /** The entry for `id`, made in its own root the first time (`make` may register cleanups with `onCleanup`). */
  open(id: string, make: () => T): T {
    const known = this.roots.get(id);
    if (known !== undefined) return known.value;
    const root = runWithOwner(this.owner, () => createRoot((dispose) => ({ value: make(), dispose }))) as { value: T; dispose: () => void };
    this.roots.set(id, root);
    return root.value;
  }

  /** Forgets `id` and runs its cleanups. */
  drop(id: string): void {
    const root = this.roots.get(id);
    if (root === undefined) return;
    this.roots.delete(id);
    root.dispose();
  }

  dropAll(): void {
    for (const id of [...this.roots.keys()]) this.drop(id);
  }
}
