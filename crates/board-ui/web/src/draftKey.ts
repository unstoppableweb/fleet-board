// One idempotency key per draft (a request's `meta.idempotency_key`): the
// same draft sent again (a retry after a lost answer) reuses its key, so the
// daemon replays the first answer instead of writing twice; a different
// draft, or any draft after `settle`, gets a fresh key. A draft is whatever
// identifies the request's effect: its text plus what it answers.
import { newIdempotencyKey } from "./api/client";

export class DraftKey {
  private current: { draft: string; key: string; params?: unknown } | null = null;

  constructor(private readonly fresh: () => string = newIdempotencyKey) {}

  /** The key for this draft: the last one when the draft is unchanged, else a fresh one. */
  for(draft: string): string {
    if (this.current?.draft !== draft) this.current = { draft, key: this.fresh() };
    return this.current.key;
  }

  /**
   * The key for this draft and the params it was first sent with: a retry
   * with that key resends those params (a version precondition too), never
   * newer ones, so one key always names one request.
   */
  sent<T>(draft: string, params: T): { key: string; params: T } {
    const key = this.for(draft);
    const current = this.current;
    if (current === null || current.key !== key) return { key, params };
    if (!("params" in current)) current.params = params;
    return { key, params: current.params as T };
  }

  /**
   * The draft was written: the next one gets a fresh key, even with the same
   * text. Given its `key`, only that send settles: a later send's key stays
   * for its own retry.
   */
  settle(key?: string): void {
    if (key === undefined || this.current?.key === key) this.current = null;
  }
}
