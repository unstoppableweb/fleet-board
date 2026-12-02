// How the unified view loads its server pages (`get_unified_column`).
// Framework-agnostic and pure. Only the unified view (a lazy
// chunk) imports it.
//
// - At most `MAX_PAGES_IN_FLIGHT` pages are in flight at one time. The daemon
//   gives `query_items` pages two read connections. So the six first pages
//   of a view that opens do not wait for each other until their deadline.
// - A waiting page starts in the order of its rank. The view's `rank` puts
//   first pages before later pages, then the visible columns, then the
//   workflow order of the columns. Pages of the same rank start in the
//   order that the view added them.
// - A retryable `unavailable` retries by itself, after a jittered wait
//   (`autoRetryDelay`). `query_busy` (the page waited for a read connection
//   and never ran) and the other ones (for example a lost connection) retry
//   up to three times. `query_budget` (the page used all of its time) retries
//   one time at most: the same page will probably stop again. After that,
//   the column shows its manual Retry.
// The store's version, `seq` and paging rules do not change: a retry sends
// the same request again, and an answer for an older generation is dropped.
// The retry policy lives with the API client, which the member and agent
// reads share.
export { autoRetryDelay } from "../api/client";

/** The most `get_unified_column` requests that one unified view has in flight. */
export const MAX_PAGES_IN_FLIGHT = 2;

/** One page request of a column. `run` sends it and handles its answer. */
export interface PageJob {
  category: string;
  /** The column's first page (it has no page yet). */
  first: boolean;
  run: () => Promise<unknown>;
}

/**
 * Starts page jobs with at most `limit` in flight, the lowest `rank` first.
 * Jobs start in a microtask, so the jobs that the view adds in one tick (the
 * six first pages of a reset) get their ranks together.
 */
export class PageQueue {
  private running = 0;
  private waiting: PageJob[] = [];
  private queued = false;

  constructor(
    /** Lower starts first. The view reads it when a slot is free, so it can read the layout of that time. */
    private readonly rank: (job: PageJob) => number,
    private readonly limit = MAX_PAGES_IN_FLIGHT,
  ) {}

  /** The jobs that run now. */
  get inFlight(): number {
    return this.running;
  }

  /** Adds a job. It starts in a microtask when a slot is free. */
  add(job: PageJob): void {
    this.waiting.push(job);
    if (this.queued) return;
    this.queued = true;
    queueMicrotask(() => {
      this.queued = false;
      this.pump();
    });
  }

  /** Drops the jobs that wait (the view closes). The jobs that run end as they do. */
  clear(): void {
    this.waiting = [];
  }

  private pump(): void {
    while (this.running < this.limit && this.waiting.length > 0) {
      let best = 0;
      let bestRank = this.rank(this.waiting[0]!);
      for (let index = 1; index < this.waiting.length; index += 1) {
        const rank = this.rank(this.waiting[index]!);
        if (rank < bestRank) {
          best = index;
          bestRank = rank;
        }
      }
      const [job] = this.waiting.splice(best, 1);
      if (job === undefined) return;
      this.running += 1;
      const done = (): void => {
        this.running -= 1;
        this.pump();
      };
      job.run().then(done, done);
    }
  }
}
