import { describe, expect, it, vi } from "vitest";
import { ApiError } from "../api/client";
import type { Agent, EventEnvelope, MethodName, Paged, ParamsOf, Rpc } from "../api/types";
import { ACTIVITY_PAGE, ActivityFeed, actorLabel, admits } from "./activity";
import { ACTOR_REFRESH_MS, ActivityActors } from "./activityActors";
import { projectTasksDirty } from "./projectTasks";

const store = "dbs_a";

function event(seq: number, kind: string, item = "tsk_1", data: Record<string, unknown> = {}, storeId = store): EventEnvelope {
  return { cursor: `${storeId}.${seq}.t`, seq, at: seq * 10, actor: "agt_a", actor_name: "alice", board: "brd_b", item, kind, data };
}

function withCard(seq: number, kind: string, id: string, number: number, title: string): EventEnvelope {
  return event(seq, kind, id, { item: { id, kind: id.startsWith("prj_") ? "project" : "task", number, title, status_id: "sts_a", version: seq } });
}

interface Call {
  method: MethodName;
  params: Record<string, unknown>;
  signal?: AbortSignal;
  resolve: (value: unknown) => void;
  reject: (error: unknown) => void;
}

/** An RPC whose calls wait until the test answers them. */
function fakeRpc(): { rpc: Rpc; calls: Call[] } {
  const calls: Call[] = [];
  const rpc = ((method: MethodName, params: ParamsOf<MethodName>, signal?: AbortSignal) =>
    new Promise((resolve, reject) => calls.push({ method, params: params as Record<string, unknown>, signal, resolve: resolve as (value: unknown) => void, reject }))) as Rpc;
  return { rpc, calls };
}

function page(items: EventEnvelope[], cursorSeq: number, next?: string): Paged<EventEnvelope> {
  return { items, cursor: `${store}.${cursorSeq}.t`, ...(next ? { next } : {}) };
}

const flush = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0));
const seqs = (feed: ActivityFeed): number[] => feed.items.map((e) => e.seq);

it("formats activity actors and redacts token-shaped names", () => {
  const entry = event(1, "item_created");
  const tokenShape = "bat_" + "a".repeat(52);
  const handle = `@${entry.actor_name}`;
  for (const display of [undefined, "   ", ` ${entry.actor_name} `, ` ${handle} `]) {
    expect(actorLabel(entry, display)).toEqual({ handle });
  }
  expect(actorLabel(entry, " Alice Chen ")).toEqual({ handle, display: "Alice Chen" });
  expect(actorLabel({ ...entry, actor_name: tokenShape }, tokenShape + " Profile")).toEqual({
    handle: "@bat_…", display: "bat_… Profile",
  });
  expect(actorLabel({ ...entry, actor: null, actor_name: "" }, "Alice Chen")).toEqual({ handle: "administrator" });
  expect(actorLabel({ ...entry, via: "local_admin" }, "Alice Chen")).toEqual({ handle, display: "Alice Chen" });
});

describe("activity actor lookups", () => {
  it("seeds from a loaded agent, refreshes changed and cleared names, and retries failures", async () => {
    vi.useFakeTimers();
    const { rpc, calls } = fakeRpc();
    const known: Agent = { id: "first", name: "first", display_name: "Original", kind: "agent", state: "active", created_at: 0 };
    const actors = new ActivityActors(rpc, (id) => id === known.id ? known : undefined);
    try {
      const first = actors.watch("first");
      const second = actors.watch("second");
      expect(first()).toBe("Original");
      expect(calls.map(({ params }) => params.agent)).toEqual(["first", "second"]);
      calls[0]?.resolve({ agent: { display_name: "Original" } });
      calls[1]?.reject(new Error("Temporary failure"));
      await vi.advanceTimersByTimeAsync(ACTOR_REFRESH_MS);
      expect(calls.slice(2).map(({ params }) => params.agent)).toEqual(["first", "second"]);
      calls[2]?.resolve({ agent: { display_name: "Renamed" } });
      calls[3]?.resolve({ agent: { display_name: "Available" } });
      await vi.advanceTimersByTimeAsync(0);
      expect([first(), second()]).toEqual(["Renamed", "Available"]);
      await vi.advanceTimersByTimeAsync(ACTOR_REFRESH_MS);
      calls[4]?.resolve({ agent: {} });
      calls[5]?.resolve({ agent: {} });
      await vi.advanceTimersByTimeAsync(0);
      expect([first(), second()]).toEqual([undefined, undefined]);
    } finally {
      actors.dispose();
      vi.useRealTimers();
    }
  });

  it("publishes a finished read and starts the next actor while its peers are pending", async () => {
    const { rpc, calls } = fakeRpc();
    const actors = new ActivityActors(rpc, () => undefined);
    try {
      const names = Array.from({ length: 6 }, (_, id) => actors.watch(String(id)));
      expect(actors.watch("1")).toBe(names[1]);
      expect(calls.map(({ params }) => params.agent)).toEqual(["0", "1", "2", "3"]);
      calls[1]?.resolve({ agent: { display_name: "Ready" } });
      await flush();
      expect(names[0]?.()).toBeUndefined();
      expect(names[1]?.()).toBe("Ready");
      expect(calls.map(({ params }) => params.agent)).toEqual(["0", "1", "2", "3", "4"]);
      calls[4]?.resolve({ agent: { display_name: "Next" } });
      await flush();
      expect(names[4]?.()).toBe("Next");
      expect(calls.map(({ params }) => params.agent)).toEqual(["0", "1", "2", "3", "4", "5"]);
    } finally {
      actors.dispose();
    }
  });

  it("cancels a read when the last watcher leaves and starts the next queued actor", async () => {
    const { rpc, calls } = fakeRpc();
    const actors = new ActivityActors(rpc, () => undefined);
    try {
      const removed = actors.watch("first");
      actors.watch("first");
      for (const id of ["second", "third", "fourth", "fifth"]) actors.watch(id);
      expect(calls).toHaveLength(4);
      actors.unwatch("first");
      expect(calls[0]?.signal?.aborted).toBe(false);
      actors.unwatch("first");
      expect(calls[0]?.signal?.aborted).toBe(true);
      expect(calls[4]?.params.agent).toBe("fifth");
      calls[0]?.resolve({ agent: { display_name: "Removed" } });
      await flush();
      expect(removed()).toBeUndefined();
      expect(calls).toHaveLength(5);
    } finally {
      actors.dispose();
    }
  });

  it("keeps names while paused and resumes both cancelled reads and periodic refreshes", async () => {
    vi.useFakeTimers();
    const { rpc, calls } = fakeRpc();
    const actors = new ActivityActors(rpc, () => undefined);
    try {
      const first = actors.watch("first");
      calls[0]?.resolve({ agent: { display_name: "Original" } });
      await vi.advanceTimersByTimeAsync(ACTOR_REFRESH_MS);
      expect(calls).toHaveLength(2);
      actors.setActive(false);
      const second = actors.watch("second");
      expect(calls[1]?.signal?.aborted).toBe(true);
      calls[1]?.resolve({ agent: { display_name: "Cancelled" } });
      await vi.advanceTimersByTimeAsync(ACTOR_REFRESH_MS * 2);
      expect(calls).toHaveLength(2);
      expect(first()).toBe("Original");
      expect(second()).toBeUndefined();

      actors.setActive(true);
      expect(calls.slice(2).map(({ params }) => params.agent)).toEqual(["first", "second"]);
      calls[2]?.resolve({ agent: { display_name: "Current" } });
      calls[3]?.resolve({ agent: { display_name: "Second" } });
      await vi.advanceTimersByTimeAsync(ACTOR_REFRESH_MS);
      expect([first(), second()]).toEqual(["Current", "Second"]);
      expect(calls.slice(4).map(({ params }) => params.agent)).toEqual(["first", "second"]);
    } finally {
      actors.dispose();
      vi.useRealTimers();
    }
  });

  it("revalidates a viewer snapshot and reuses verified names across drawer mounts for the same RPC", async () => {
    vi.useFakeTimers();
    const { rpc, calls } = fakeRpc();
    const viewer: Agent = { id: "viewer", name: "viewer", display_name: "Signed-in name", kind: "human", state: "active", created_at: 0 };
    const mount = (client: Rpc) => new ActivityActors(client, () => viewer);
    let actors = mount(rpc);
    try {
      const initial = actors.watch(viewer.id);
      expect(initial()).toBe("Signed-in name");
      calls[0]?.reject(new Error("Temporary failure"));
      await vi.advanceTimersByTimeAsync(0);
      actors.dispose();

      actors = mount(rpc);
      const retry = actors.watch(viewer.id);
      expect(retry()).toBe("Signed-in name");
      expect(calls).toHaveLength(2);
      calls[1]?.resolve({ agent: { display_name: "Current name" } });
      await vi.advanceTimersByTimeAsync(0);
      expect(retry()).toBe("Current name");
      actors.dispose();

      actors = mount(rpc);
      expect(actors.watch(viewer.id)()).toBe("Current name");
      expect(calls).toHaveLength(2);
      await vi.advanceTimersByTimeAsync(ACTOR_REFRESH_MS);
      calls[2]?.resolve({ agent: {} });
      await vi.advanceTimersByTimeAsync(0);
      actors.dispose();

      actors = mount(rpc);
      expect(actors.watch(viewer.id)()).toBeUndefined();
      expect(calls).toHaveLength(3);

      const other = fakeRpc();
      const otherDrawer = mount(other.rpc);
      try {
        expect(otherDrawer.watch(viewer.id)()).toBe("Signed-in name");
        expect(other.calls).toHaveLength(1);
      } finally {
        otherDrawer.dispose();
      }
    } finally {
      actors.dispose();
      vi.useRealTimers();
    }
  });

  it("ignores a replaced row's lookup and aborts lookups on disposal", async () => {
    const { rpc, calls } = fakeRpc();
    const actors = new ActivityActors(rpc, () => undefined);
    try {
      const previous = actors.watch("first");
      await flush();
      actors.unwatch("first");
      const current = actors.watch("first");
      calls[0]?.resolve({ agent: { display_name: "Earlier" } });
      await flush();
      expect([previous(), current()]).toEqual([undefined, undefined]);
      expect(calls).toHaveLength(2);
      actors.dispose();
      expect(calls[1]?.signal?.aborted).toBe(true);
      calls[1]?.resolve({ agent: { display_name: "Later" } });
      await flush();
      expect(current()).toBeUndefined();
    } finally {
      actors.dispose();
    }
  });
});

describe("project task activity", () => {
  it("shows each event once across pages and replaces the list when reopened", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b", { project: "prj_1" });
    const open = feed.reload();
    expect(calls[0]?.params).toEqual({ project: "prj_1", limit: ACTIVITY_PAGE });
    calls[0]?.resolve(page([event(3, "item_updated")], 3, "older"));
    await open;

    const older = feed.loadMore();
    expect(calls[1]?.params).toEqual({ project: "prj_1", limit: ACTIVITY_PAGE, after: "older" });
    calls[1]?.resolve(page([event(3, "item_updated"), event(2, "item_created")], 3));
    await older;
    expect(seqs(feed)).toEqual([3, 2]);

    const reopen = feed.reload();
    expect(calls[2]?.params).toEqual({ project: "prj_1", limit: ACTIVITY_PAGE });
    calls[2]?.resolve(page([event(4, "item_moved"), event(3, "item_updated")], 4));
    await reopen;
    expect(seqs(feed)).toEqual([4, 3]);
  });
});

it("marks project task scans dirty for task changes and local board reorders", () => {
  const dirty = (entry: EventEnvelope): boolean => projectTasksDirty(entry, "brd_b", "prj_1", new Set(["tsk_1"]));
  expect(dirty(event(1, "item_updated"))).toBe(true);
  expect(dirty(event(2, "item_updated", "tsk_2"))).toBe(false);
  expect(dirty(event(3, "comment_deleted"))).toBe(false);
  expect(dirty({ ...event(4, "statuses_reordered"), item: undefined })).toBe(true);
  expect(dirty({ ...event(5, "column_reranked"), item: undefined })).toBe(true);
  expect(dirty({ ...event(6, "column_reranked"), item: undefined, board: "brd_other" })).toBe(false);
});

describe("admits", () => {
  it("takes item-scoped events, never counters, filtered by kind group", () => {
    expect(admits(event(1, "item_moved"), [])).toBe(true);
    expect(admits(event(1, "item_counters"), [])).toBe(false);
    expect(admits({ ...event(1, "label_created"), item: undefined }, [])).toBe(false);
    expect(admits({ ...event(1, "item_deleted"), item: undefined, data: { item_id: "tsk_1" } }, [])).toBe(true);
    expect(admits(event(1, "owner_changed"), ["handoff"])).toBe(true);
    expect(admits(event(1, "item_claimed"), ["handoff"])).toBe(true);
    expect(admits(event(1, "item_moved"), ["handoff"])).toBe(false);
    expect(admits(event(1, "comment_added"), ["comments", "status"])).toBe(true);
    expect(admits(event(1, "item_updated"), ["comments", "status"])).toBe(false);
  });
});

describe("ActivityFeed", () => {
  it("reads the first page newest first and pages older with the keyset token", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.load();
    expect(calls[0]?.method).toBe("activity");
    expect(calls[0]?.params).toEqual({ board: "brd_b", limit: ACTIVITY_PAGE });
    calls[0]?.resolve(page([event(30, "item_moved"), event(20, "item_updated")], 30, "tok-1"));
    await loading;
    expect(seqs(feed)).toEqual([30, 20]);
    expect(feed.more).toBe(true);

    const more = feed.loadMore();
    expect(calls[1]?.params).toEqual({ board: "brd_b", limit: ACTIVITY_PAGE, after: "tok-1" });
    // Overlap is harmless: deduplicated by seq.
    calls[1]?.resolve(page([event(20, "item_updated"), event(10, "item_created")], 30));
    await more;
    expect(seqs(feed)).toEqual([30, 20, 10]);
    expect(feed.more).toBe(false);
    await feed.loadMore();
    expect(calls).toHaveLength(2);
  });

  it("retries expired activity pagination from the first page", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const initial = feed.load();
    calls[0]?.resolve(page([event(3, "item_updated")], 3, "expired"));
    await initial;
    const older = feed.loadMore();
    calls[1]?.reject(new ApiError({ code: "snapshot_required", message: "Reload", retryable: false }, 410));
    await older;
    const retry = feed.retry();
    expect(calls[2]?.params.after).toBeUndefined();
    calls[2]?.resolve(page([event(4, "item_moved")], 4));
    await retry;
    expect(seqs(feed)).toEqual([4]);
  });

  it("sends the kind filter and starts over when it changes; an older epoch's answer is dropped", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const first = feed.load();
    const filtered = feed.setKinds(["subscribers", "handoff"]);
    // Kinds go in the panel's order, whatever order they were toggled in.
    expect(calls[1]?.params).toEqual({ board: "brd_b", limit: ACTIVITY_PAGE, kinds: ["handoff", "subscribers"] });
    calls[1]?.resolve(page([event(9, "owner_changed")], 12));
    calls[0]?.resolve(page([event(12, "item_moved"), event(9, "owner_changed")], 12));
    await Promise.all([first, filtered]);
    expect(seqs(feed)).toEqual([9]);
    expect(feed.kinds).toEqual(["handoff", "subscribers"]);

    const all = feed.setKinds([]);
    expect(calls[2]?.params).toEqual({ board: "brd_b", limit: ACTIVITY_PAGE });
    expect(feed.items).toEqual([]);
    calls[2]?.resolve(page([event(12, "item_moved")], 12));
    await all;
    expect(seqs(feed)).toEqual([12]);
  });

  it("prepends live events after the first page that the filter admits, once", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.setKinds(["handoff"]);
    // Held while the first page loads: one already in it, one after it.
    feed.applyEvent(event(5, "owner_changed"));
    feed.applyEvent(event(7, "item_claimed"));
    calls[0]?.resolve(page([event(5, "owner_changed")], 6));
    await loading;
    expect(seqs(feed)).toEqual([7, 5]);
    feed.applyEvent(event(8, "item_moved"));
    feed.applyEvent(event(9, "item_released"));
    feed.applyEvent(event(9, "item_released"));
    feed.applyEvent(event(10, "item_counters"));
    feed.applyEvent(event(11, "owner_changed", "tsk_1", {}, "dbs_other"));
    expect(seqs(feed)).toEqual([9, 7, 5]);
  });

  it("reads the first page again after held live events overflow", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.load();
    for (let seq = 1; seq <= 1001; seq += 1) feed.applyEvent(event(seq, "item_moved"));
    calls[0]?.resolve(page([], 0));
    await loading;
    expect(calls).toHaveLength(2);
    calls[1]?.resolve(page([event(1001, "item_moved")], 1001));
    await flush();
    expect(seqs(feed)).toEqual([1001]);
  });

  it("a failed page keeps the list and offers a retry", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.load();
    calls[0]?.resolve(page([event(3, "item_moved")], 3, "tok"));
    await loading;
    const more = feed.loadMore();
    calls[1]?.reject(new ApiError({ code: "unavailable", message: "try again", retryable: true }, 503));
    await more;
    expect(feed.error).not.toBeNull();
    expect(seqs(feed)).toEqual([3]);
    const retry = feed.retry();
    expect(calls[2]?.params.after).toBe("tok");
    calls[2]?.resolve(page([event(2, "item_moved")], 3));
    await retry;
    expect(feed.error).toBeNull();
    expect(seqs(feed)).toEqual([3, 2]);
  });

  it("a reload (after a board reset) empties the list and reads it again", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.load();
    calls[0]?.resolve(page([event(3, "item_moved")], 3));
    await loading;
    const reload = feed.load();
    expect(feed.items).toEqual([]);
    calls[1]?.resolve(page([event(4, "item_moved"), event(3, "item_moved")], 4));
    await reload;
    expect(seqs(feed)).toEqual([4, 3]);
  });

  it("names items from the cards it saw, else one get_item per id (deleted: gone)", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.load();
    calls[0]?.resolve(page([withCard(5, "item_moved", "tsk_1", 4, "Newer title"), withCard(2, "item_created", "tsk_1", 4, "Old title"), event(1, "comment_added", "tsk_2")], 5));
    await loading;
    expect(feed.item("tsk_1")).toMatchObject({ number: 4, title: "Newer title", kind: "task" });
    expect(feed.item("tsk_2")).toBeUndefined();
    feed.resolve("tsk_2");
    feed.resolve("tsk_2");
    feed.resolve("tsk_3");
    expect(calls.filter((c) => c.method === "get_item").map((c) => c.params.item)).toEqual(["tsk_2", "tsk_3"]);
    calls[1]?.resolve({ item: { id: "tsk_2", kind: "task", number: 7, title: "Looked up" }, cursor: `${store}.5.t` });
    calls[2]?.reject(new ApiError({ code: "not_found", message: "no such item", retryable: false }, 404));
    await flush();
    expect(feed.item("tsk_2")).toMatchObject({ number: 7, title: "Looked up" });
    expect(feed.item("tsk_3")?.gone).toBe(true);
  });
});

describe("My Activity", () => {
  it("a move spans two pages and a board filter excludes the arrival", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, { mine: true });
    const item = { id: "tsk_1", version: 4 };
    const arrival = event(9, "item_board_changed", item.id, { item, departure: false });
    const departure = { ...event(8, "item_board_changed", item.id, { item, departure: true }), board: "brd_a" };
    const first = feed.load();
    calls[0]?.resolve(page([arrival], 9, "older"));
    await first;
    const older = feed.loadMore();
    calls[1]?.resolve(page([departure, event(7, "item_board_changed", item.id, { item: { ...item, version: 3 } })], 9));
    await older;
    expect(seqs(feed)).toEqual([9, 7]);

    const filtered = feed.setFilters([departure.board], []);
    calls[2]?.resolve(page([departure], 9));
    await filtered;
    expect(seqs(feed)).toEqual([8]);
  });

  it("only the current empty page ends loading after a filter change", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, { mine: true });
    const states: boolean[][] = [];
    feed.subscribe(() => states.push([feed.loaded, feed.loading, feed.more]));
    const first = feed.load();
    const filtered = feed.setFilters([], ["prj_1"]);
    calls[0]?.resolve(page([], 9));
    await first;
    expect(feed.loading).toBe(true);
    calls[1]?.resolve(page([], 10, "scan-1"));
    await filtered;
    expect(states.at(-1)).toEqual([true, false, true]);
    const older = feed.loadMore();
    calls[2]?.resolve(page([], 10));
    await older;
    expect(states.at(-1)).toEqual([true, false, false]);
  });

  it("an empty page has a continuation and the next page overlaps the first", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, { mine: true });
    const query = { all_boards: true, source: "me", limit: 50, boards: ["brd_a", "brd_b"], projects: ["prj_1"], kinds: ["status"] };
    const first = feed.setFilters(query.boards, query.projects, ["status"]);
    expect(calls[0]?.params).toStrictEqual(query);
    calls[0]?.resolve(page([event(8, "item_moved")], 9, "scan-1"));
    await first;
    const empty = feed.loadMore();
    expect(calls[1]?.params).toStrictEqual({ ...query, after: "scan-1" });
    calls[1]?.resolve(page([], 10, "scan-2"));
    await empty;
    expect(feed.more).toBe(true);
    expect(seqs(feed)).toEqual([8]);
    const older = feed.loadMore();
    expect(calls[2]?.params).toStrictEqual({ ...query, after: "scan-2" });
    calls[2]?.resolve(page([event(8, "item_moved"), { ...event(6, "item_moved"), board: "brd_a" }], 10));
    await older;
    expect(seqs(feed)).toEqual([8, 6]);
    expect(feed.more).toBe(false);
  });

  it("a filter change supersedes a page, a continuation error and a reference lookup", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, { mine: true, resolveRefs: true });
    const first = feed.load();
    expect(calls[0]?.params).toStrictEqual({ all_boards: true, source: "me", limit: 50 });
    calls[0]?.resolve(page([withCard(8, "item_updated", "tsk_1", 1, "At event time")], 8, "next"));
    await first;
    expect(feed.item("tsk_1")).toBeUndefined();
    feed.resolve("tsk_1");
    await flush();
    expect(calls[1]?.method).toBe("resolve_items");
    const older = feed.loadMore();
    const filtered = feed.setFilters([], ["prj_1"]);
    const current = feed.setKinds(["comments"]);
    expect(calls[4]?.params).toStrictEqual({ all_boards: true, source: "me", limit: 50, projects: ["prj_1"], kinds: ["comments"] });
    calls[1]?.resolve({ items: [{ ref: "tsk_1", item: { id: "tsk_1", title: "Other selection" } }] });
    calls[2]?.reject({ code: "snapshot_required" });
    calls[3]?.resolve(page([event(7, "item_created")], 9, "unused"));
    await Promise.all([older, filtered]);
    expect(feed.loading).toBe(true);
    expect(feed.error).toBeNull();
    expect(feed.items).toEqual([]);
    expect(feed.next).toBeUndefined();
    expect(feed.item("tsk_1")).toBeUndefined();
    expect(calls).toHaveLength(5);
    calls[4]?.resolve(page([event(5, "comment_added")], 10));
    await current;
    feed.applyEvent({ ...event(11, "comment_added"), actor: "agt_b" });
    expect(seqs(feed)).toEqual([5]);
  });

  it("a continuation expires and the first page also requires a snapshot", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, { mine: true });
    const first = feed.setFilters(["brd_b"], [], ["comments"]);
    calls[0]?.resolve(page([event(9, "comment_added")], 9, "expired"));
    await first;
    const older = feed.loadMore();
    calls[1]?.reject({ code: "snapshot_required" });
    await flush();
    expect(calls[2]?.params).toStrictEqual({ all_boards: true, source: "me", limit: 50, boards: ["brd_b"], kinds: ["comments"] });
    expect(feed.items).toEqual([]);
    expect(feed.more).toBe(false);
    expect(feed.loading).toBe(true);
    expect(feed.restarting).toBe(true);
    calls[2]?.reject({ code: "snapshot_required" });
    await older;
    expect(calls).toHaveLength(3);
    expect(feed.restarting).toBe(false);
    expect(feed.error).toEqual({ code: "snapshot_required" });
    const retry = feed.retry();
    expect(calls[3]?.params).toStrictEqual(calls[0]?.params);
    calls[3]?.resolve(page([event(2, "comment_added")], 2));
    await retry;
    expect(seqs(feed)).toEqual([2]);
  });

  it("a failed batch retries in place and a missing item does not retry", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, { mine: true, resolveRefs: true });
    const load = feed.load();
    calls[0]?.resolve(page([event(8, "comment_added"), event(7, "comment_added", "tsk_2")], 8, "older"));
    await load;
    feed.resolve("tsk_1");
    feed.resolve("tsk_2");
    await flush();
    calls[1]?.reject({ code: "unavailable" });
    await flush();
    expect(feed.lookupFailed("tsk_1")).toBe(true);
    expect(feed.lookupFailed("tsk_2")).toBe(true);
    feed.resolve("tsk_1", true);
    expect(feed.lookupFailed("tsk_2")).toBe(false);
    await flush();
    expect(calls[2]).toMatchObject({ method: "resolve_items", params: { refs: ["tsk_1", "tsk_2"] } });
    const item = { id: "tsk_1", number: 1, board_id: "brd_b", title: "Found", kind: "task" };
    calls[2]?.resolve({ items: [{ ref: item.id, item }], cursor: `${store}.8.t` });
    await flush();
    expect(feed.item("tsk_1")?.title).toBe("Found");
    expect(feed.item("tsk_2")).toBeUndefined();
    expect(feed.lookupFailed("tsk_2")).toBe(false);
    feed.resolve("tsk_2");
    await flush();
    expect(calls).toHaveLength(3);
    expect(seqs(feed)).toEqual([8, 7]);
    expect(feed.more).toBe(true);
  });

  it("a lookup omits an item and a selected board becomes unreadable", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, { mine: true, resolveRefs: true });
    const first = feed.setFilters(["brd_b"], []);
    calls[0]?.resolve(page([event(8, "comment_added"), event(7, "comment_added", "tsk_2")], 8, "next"));
    await first;
    feed.resolve("tsk_1");
    feed.resolve("tsk_2");
    await flush();
    expect(calls[1]?.params).toEqual({ refs: ["tsk_1", "tsk_2"] });
    const item = { id: "tsk_1", number: 7, board_id: "brd_c", board_slug: "new", title: "Moved", kind: "task" };
    calls[1]?.resolve({ items: [{ ref: item.id, item }], cursor: `${store}.9.t` });
    await flush();
    expect(feed.item("tsk_1")).toMatchObject({ board: "brd_c", slug: "new", number: 7, title: "Moved" });
    expect(feed.item("tsk_2")).toBeUndefined();
    const older = feed.loadMore();
    calls[2]?.reject({ code: "not_found" });
    await older;
    expect(feed.items).toEqual([]);
    expect(feed.item("tsk_1")).toBeUndefined();
    expect(feed.more).toBe(false);
    const retry = feed.retry();
    expect(calls[3]?.params).toStrictEqual({ all_boards: true, source: "me", boards: ["brd_b"], limit: 50 });
    calls[3]?.resolve(page([], 11));
    await retry;
  });
});

describe("ActivityFeed bookkeeping", () => {
  it("leaves counters out of pages too", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.load();
    calls[0]?.resolve(page([event(4, "item_counters"), event(3, "item_moved")], 4));
    await loading;
    expect(seqs(feed)).toEqual([3]);
  });
});

describe("ActivityFeed and subscriber echoes", () => {
  it("leaves the item_updated echo of a subscriber change out of pages and live events", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const echo = (seq: number) => event(seq, "item_updated", "tsk_1", { changes: [{ field: "subscribers", added: [{ id: "agt_x", name: "x" }], removed: [] }] });
    const loading = feed.load();
    calls[0]?.resolve(page([echo(3), event(2, "subscribers_changed")], 3));
    await loading;
    feed.applyEvent(event(4, "subscribers_changed"));
    feed.applyEvent(echo(5));
    expect(seqs(feed)).toEqual([4, 2]);
  });
});

describe("ActivityFeed reload", () => {
  it("forgets cached item names on a reload: after a reset the new title shows", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const first = feed.load();
    calls[0]?.resolve(page([withCard(5, "item_moved", "tsk_1", 4, "Old title"), event(4, "comment_added", "tsk_2")], 5));
    await first;
    feed.resolve("tsk_2");
    calls[1]?.resolve({ item: { id: "tsk_2", kind: "task", number: 7, title: "Old looked up" }, cursor: `${store}.5.t` });
    await flush();
    expect(feed.item("tsk_1")?.title).toBe("Old title");
    expect(feed.item("tsk_2")?.title).toBe("Old looked up");

    // A lookup still in flight when the board resets is disowned.
    feed.resolve("tsk_3");
    const reload = feed.reload();
    expect(feed.item("tsk_1")).toBeUndefined();
    expect(feed.item("tsk_2")).toBeUndefined();
    const lookup3 = calls.find((c) => c.method === "get_item" && c.params.item === "tsk_3");
    // The first page after the reset carries the renamed card (an older seq than before: a restored store).
    const reloadPage = calls[calls.length - 1];
    expect(reloadPage?.method).toBe("activity");
    reloadPage?.resolve(page([withCard(3, "item_updated", "tsk_1", 4, "New title"), event(2, "comment_added", "tsk_2")], 3));
    await reload;
    lookup3?.resolve({ item: { id: "tsk_3", kind: "task", number: 9, title: "Stale" }, cursor: `${store}.5.t` });
    await flush();
    expect(feed.item("tsk_1")?.title).toBe("New title");
    expect(feed.item("tsk_3")).toBeUndefined();
    // An item without a card in the new page is looked up again.
    expect(feed.item("tsk_2")).toBeUndefined();
    feed.resolve("tsk_2");
    const again = calls[calls.length - 1];
    expect(again?.method).toBe("get_item");
    again?.resolve({ item: { id: "tsk_2", kind: "task", number: 7, title: "New looked up" }, cursor: `${store}.3.t` });
    await flush();
    expect(feed.item("tsk_2")?.title).toBe("New looked up");
  });
});

describe("ActivityFeed and board-level events", () => {
  const boardEvent = (seq: number, kind: string, data: Record<string, unknown> = {}): EventEnvelope => ({ ...event(seq, kind, "tsk_1", { board_id: "brd_b", ...data }), item: undefined });
  const member = { agent: { id: "agt_b", name: "bob" }, auto: false };

  it("admits the four board-level kinds live by their kind group, never another board-level kind", () => {
    expect(admits(boardEvent(1, "board_updated", { fields: ["move_policy"] }), [])).toBe(true);
    expect(admits(boardEvent(1, "board_updated"), ["edits"])).toBe(true);
    expect(admits(boardEvent(1, "board_updated"), ["subscribers"])).toBe(false);
    for (const kind of ["member_joined", "member_left", "member_role_changed"]) {
      expect(admits(boardEvent(1, kind, member), [])).toBe(true);
      expect(admits(boardEvent(1, kind, member), ["subscribers"])).toBe(true);
      expect(admits(boardEvent(1, kind, member), ["edits", "handoff"])).toBe(false);
    }
    // Other board events (statuses, labels, a future kind) are not activity live.
    expect(admits(boardEvent(1, "status_created"), [])).toBe(false);
    expect(admits(boardEvent(1, "board_archived"), [])).toBe(false);
  });

  it("keeps board rows from pages and prepends live ones the filter admits", async () => {
    const { rpc, calls } = fakeRpc();
    const feed = new ActivityFeed(rpc, "brd_b");
    const loading = feed.setKinds(["subscribers"]);
    calls[0]?.resolve(page([boardEvent(4, "member_role_changed", { ...member, role: "admin", previous_role: "member" }), event(3, "subscribers_changed")], 4));
    await loading;
    expect(seqs(feed)).toEqual([4, 3]);
    feed.applyEvent(boardEvent(5, "member_joined", member));
    feed.applyEvent(boardEvent(6, "board_updated", { fields: ["instructions"] }));
    feed.applyEvent(boardEvent(7, "member_left", member));
    feed.applyEvent(boardEvent(8, "member_role_changed", { ...member, role: "member", previous_role: "admin" }));
    feed.applyEvent(boardEvent(9, "status_created"));
    expect(seqs(feed)).toEqual([8, 7, 5, 4, 3]);
  });
});
