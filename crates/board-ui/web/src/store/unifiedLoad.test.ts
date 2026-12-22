// The unified view's page loading rules (PR F): the automatic
// retries for each `unavailable` reason, and at most two pages in flight with
// the visible first pages first. The Playwright case in `e2e/tests/board.spec.ts`
// runs the same flow against a real daemon.
import { describe, expect, it } from "vitest";
import { ApiError, queryStopRetryDelay } from "../api/client";
import { autoRetryDelay, MAX_PAGES_IN_FLIGHT, PageQueue, type PageJob } from "./unifiedLoad";

const unavailable = (reason?: string, retryable = true): ApiError =>
  new ApiError({ code: "unavailable", message: "x", ...(reason === undefined ? {} : { details: { reason } }), retryable }, 503);

describe("autoRetryDelay", () => {
  it("retries query_busy three times with jittered backoff, then stops", () => {
    const busy = unavailable("query_busy");
    const low = [0, 1, 2].map((attempt) => autoRetryDelay(busy, attempt, () => 0));
    const high = [0, 1, 2].map((attempt) => autoRetryDelay(busy, attempt, () => 0.999));
    expect(low).toEqual([125, 500, 1250]);
    for (const [index, delay] of high.entries()) expect(delay).toBeGreaterThan(low[index]! * 2.9);
    expect(autoRetryDelay(busy, 3, () => 0.5)).toBeUndefined();
  });
  it("retries a transport failure (unavailable, no reason) as busy", () => {
    expect(autoRetryDelay(unavailable(), 0, () => 0.5)).toBe(250);
    expect(autoRetryDelay(unavailable(), 2, () => 0.5)).toBe(2500);
  });
  it("retries query_budget one time at most", () => {
    const budget = unavailable("query_budget");
    expect(autoRetryDelay(budget, 0, () => 0.5)).toBe(1000);
    expect(autoRetryDelay(budget, 1, () => 0.5)).toBeUndefined();
  });
  it("waits at least one second and retries rate-limited pages at most three times", () => {
    const limited = { code: "rate_limited", retryable: true };
    expect([0, 1, 2].map((attempt) => autoRetryDelay(limited, attempt, () => 0))).toEqual([1000, 2000, 4000]);
    expect(autoRetryDelay(limited, 0, () => 0.5)).toBe(1250);
    expect(autoRetryDelay(limited, 3)).toBeUndefined();
    expect(autoRetryDelay({ ...limited, retryable: false }, 0)).toBeUndefined();
    expect(queryStopRetryDelay(limited, 0)).toBeUndefined();
    expect(queryStopRetryDelay({ ...limited, details: { reason: "query_busy" } }, 0)).toBeUndefined();
  });
  it("never retries other errors", () => {
    expect(autoRetryDelay(unavailable("query_busy", false), 0)).toBeUndefined();
    expect(autoRetryDelay(new ApiError({ code: "conflict", message: "x", retryable: true }, 409), 0)).toBeUndefined();
    expect(autoRetryDelay(new ApiError({ code: "invalid_request", message: "x", retryable: false }, 400), 0)).toBeUndefined();
    expect(autoRetryDelay(new Error("boom"), 0)).toBeUndefined();
  });
});

describe("PageQueue", () => {
  const deferred = () => {
    let resolve!: () => void;
    const promise = new Promise<void>((r) => (resolve = r));
    return { promise, resolve };
  };
  const flush = () => new Promise((r) => setTimeout(r, 0));

  it("keeps at most two pages in flight, visible first pages first", async () => {
    expect(MAX_PAGES_IN_FLIGHT).toBe(2);
    const visible = new Set(["review", "done"]);
    const queue = new PageQueue((job) => (job.first ? 0 : 2) + (visible.has(job.category) ? 0 : 1));
    const started: string[] = [];
    const gates = new Map<string, ReturnType<typeof deferred>>();
    let most = 0;
    let now = 0;
    const job = (category: string, first = true): PageJob => ({
      category,
      first,
      run: async () => {
        started.push(category);
        now += 1;
        most = Math.max(most, now);
        const gate = deferred();
        gates.set(category, gate);
        await gate.promise;
        now -= 1;
      },
    });
    // The view opens: six first pages in workflow order. The two visible
    // ones start first, in the same tick.
    for (const category of ["backlog", "queued", "active", "review", "blocked", "done"]) queue.add(job(category));
    await Promise.resolve();
    expect(started).toEqual(["review", "done"]);
    expect(queue.inFlight).toBe(2);
    // A later page waits behind every first page.
    queue.add(job("queued-next", false));
    for (const [name, next] of [
      ["review", "backlog"],
      ["done", "queued"],
      ["backlog", "active"],
      ["queued", "blocked"],
      ["active", "queued-next"],
    ] as const) {
      gates.get(name)!.resolve();
      await flush();
      expect(started.at(-1)).toBe(next);
    }
    for (const name of ["blocked", "queued-next"]) {
      gates.get(name)!.resolve();
      await flush();
    }
    expect(started).toEqual(["review", "done", "backlog", "queued", "active", "blocked", "queued-next"]);
    expect(most).toBe(2);
    expect(queue.inFlight).toBe(0);
  });

  it("frees the slot of a page that fails, and clear drops the waiting pages", async () => {
    const queue = new PageQueue(() => 0);
    const started: string[] = [];
    let finishB: () => void = () => undefined;
    queue.add({ category: "a", first: true, run: () => Promise.reject(new Error("x")) });
    queue.add({ category: "b", first: true, run: () => new Promise<void>((resolve) => (finishB = resolve)) });
    queue.add({
      category: "c",
      first: true,
      run: () => {
        started.push("c");
        return new Promise(() => undefined);
      },
    });
    queue.add({ category: "d", first: true, run: async () => void started.push("d") });
    await flush();
    // `a` failed and freed its slot, `b` and `c` run, `d` waits.
    expect(started).toEqual(["c"]);
    queue.clear();
    // `b` ends after the clear and frees a slot: the dropped `d` must not start.
    finishB();
    await flush();
    expect(started).toEqual(["c"]);
    expect(queue.inFlight).toBe(1);
  });
});
