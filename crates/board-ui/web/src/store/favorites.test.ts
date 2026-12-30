import { describe, expect, it, vi } from "vitest";
import type { EventEnvelope, InboxEventEnvelope, ItemCard, ItemQuery, RequestMeta, Rpc } from "../api/types";
import { Favorites, type Star } from "./favorites";
import { FavoriteQuery } from "./favoriteQuery";

function deferred<Value>() {
  let resolve!: (value: Value) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<Value>((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}

function transport(onRequest?: () => void) {
  const calls: { method: string; params: unknown; meta?: RequestMeta; reply: ReturnType<typeof deferred<unknown>> }[] = [];
  let arrival = deferred<void>();
  let index = 0;
  const rpc = ((method: string, params: unknown, _signal?: AbortSignal, meta?: RequestMeta) => {
    onRequest?.();
    const reply = deferred<unknown>();
    calls.push({ method, params, meta, reply });
    arrival.resolve();
    arrival = deferred<void>();
    return reply.promise;
  }) as Rpc;
  const next = async (method: string) => {
    if (index === calls.length) await arrival.promise;
    const call = calls[index++]!;
    expect(call.method).toBe(method);
    return call;
  };
  return { rpc, calls, next };
}

const item = "tsk_1";
const change = { kind: "favorites_changed", data: {} } as InboxEventEnvelope;
function session() {
  const events = new Set<(event: InboxEventEnvelope) => void>();
  const resets = new Set<() => void>();
  const reloads = new Set<() => void>();
  const subscriptions = () => events.size + resets.size + reloads.size;
  const wire = transport(() => expect(subscriptions()).toBe(3));
  const favorites = new Favorites({
    onEvent(listener) { events.add(listener); return () => events.delete(listener); },
    onReset(listener) { resets.add(listener); return () => resets.delete(listener); },
    controller: { onReloaded(listener) { reloads.add(listener); return () => reloads.delete(listener); } },
  }, wire.rpc, () => { throw Error("unexpected sign-out"); });
  const seen: Star[] = [];
  const watch = () => favorites.watch(item, (star) => seen.push(star));
  const stop = watch();
  const answer = async (on: boolean) => {
    const read = await wire.next("list_favorites");
    expect(read.params).toEqual({ item });
    read.reply.resolve({ items: on ? [item] : [], inbox_cursor: "private.999" });
    await read.reply.promise;
  };
  return {
    ...wire, favorites, watch, stop, answer, seen, last: () => seen.at(-1),
    event: () => events.forEach((send) => send(change)),
    reset: () => resets.forEach((send) => send()),
    reload: () => reloads.forEach((send) => send()),
    subscriptions,
  };
}

describe("session favorites", () => {
  it("rejects a late exact read after a newer result and after loss of scope", async () => {
    const client = session();
    expect(client.subscriptions()).toBe(3);
    const old = await client.next("list_favorites");
    client.event();
    await client.answer(true);
    old.reply.resolve({ items: [] });
    await old.reply.promise;
    expect(client.last()?.value).toBe(true);
    client.event();
    const lost = await client.next("list_favorites");
    client.stop();
    client.watch();
    expect(client.last()?.value).toBeUndefined();
    lost.reply.resolve({ items: [item] });
    await lost.reply.promise;
    expect(client.last()?.value).toBeUndefined();
    await client.answer(false);
    expect(client.last()?.value).toBe(false);
  });

  it("serializes a write across remounts and coalesces private changes after failure", async () => {
    const client = session();
    await client.answer(false);
    const writing = client.favorites.toggle(item);
    expect(client.last()).toMatchObject({ value: true, busy: true });
    const write = await client.next("favorite");
    expect(write.params).toEqual({ item });
    expect(write.meta?.idempotency_key).toBeTruthy();
    client.stop();
    client.watch();
    client.event();
    client.event();
    await client.favorites.toggle(item);
    expect(client.calls).toHaveLength(2);
    write.reply.reject(Error("uncertain"));
    await writing;
    expect(client.last()?.value).toBeUndefined();
    await client.answer(true);
    expect(client.calls).toHaveLength(3);
    expect(client.last()?.value).toBe(true);
    const second = client.favorites.toggle(item);
    const remove = await client.next("unfavorite");
    expect(remove.meta?.idempotency_key).not.toBe(write.meta?.idempotency_key);
    remove.reply.resolve({ cursor: "board.1", inbox_cursor: "private.2", replayed: false });
    await second;
    expect(client.last()?.value).toBe(false);
  });

  it("rolls back only the current intent and confirms an uncertain result without a second write", async () => {
    const client = session();
    await client.answer(true);
    const refresh: boolean[] = [];
    const off = client.favorites.observe((ready) => refresh.push(ready));
    const writing = client.favorites.toggle(item);
    const write = await client.next("unfavorite");
    client.event();
    client.event();
    expect(refresh.filter(Boolean)).toHaveLength(1);
    write.reply.reject(Error("uncertain"));
    await writing;
    expect(refresh.filter(Boolean)).toHaveLength(2);
    off();
    expect(client.seen.some((star) => star.writeFailed && star.value === true)).toBe(true);
    await client.answer(false);
    expect(client.last()?.value).toBe(false);
    expect(client.calls).toHaveLength(3);
  });

  it("waits for the inbox snapshot after a reset during a read or write", async () => {
    const client = session();
    const before = await client.next("list_favorites");
    client.reset();
    before.reply.resolve({ items: [item] });
    await before.reply.promise;
    expect(client.last()?.value).toBeUndefined();
    expect(client.calls).toHaveLength(1);
    client.reload();
    await client.answer(false);
    const writing = client.favorites.toggle(item);
    const write = await client.next("favorite");
    client.reset();
    client.reload();
    expect(client.last()?.value).toBeUndefined();
    expect(client.calls).toHaveLength(3);
    write.reply.resolve({ cursor: "old.9" });
    await writing;
    expect(client.last()?.value).toBeUndefined();
    await client.answer(false);
    expect(client.last()?.value).toBe(false);
  });

  it("clears the old identity immediately and ignores late replies", async () => {
    const old = session();
    await old.answer(true);
    const writing = old.favorites.toggle(item);
    const write = await old.next("unfavorite");
    old.favorites.dispose();
    expect(old.subscriptions()).toBe(0);
    expect(old.last()?.value).toBeUndefined();
    const replacement = session();
    await replacement.answer(false);
    write.reply.reject(Error("late"));
    await writing;
    old.event();
    expect(old.last()?.value).toBeUndefined();
    expect(old.calls).toHaveLength(2);
    expect(replacement.last()?.value).toBe(false);
  });
});

const query: ItemQuery = { all_boards: true, kind: "task", filter: "favorite:me", group_by: "status_category", order: "unified", limit: 50 };
const card = (id: string) => ({ id, board_id: "brd_a", kind: "task" }) as ItemCard;
const page = (ids: string[], next?: string, total = 5) => ({
  cursor: "board.9", items: [], groups: [{ key: "active", items: ids.map(card), total, next }],
});

function listing(params = query) {
  const wire = transport();
  const merged: string[] = [];
  let signal!: AbortSignal;
  const pages = new FavoriteQuery(wire.rpc, (cards, _cursor, active) => {
    signal = active;
    merged.push(...cards.map((entry) => entry.id));
    return new Set(cards.map((entry) => entry.id).filter((id) => id !== "deleted"));
  }, () => {}, () => { throw Error("unexpected sign-out"); });
  pages.load(params);
  const ids = () => pages.groups.get("active")?.rows;
  const next = () => wire.next("query_items");
  const answer = async (value: unknown) => {
    const { reply } = await next();
    reply.resolve(value);
    await reply.promise;
  };
  return { pages, ids, next, answer, merged, calls: wire.calls, get signal() { return signal; } };
}

describe("favorite pages", () => {
  const update = (item: string, field = "priority"): EventEnvelope => ({
    cursor: "board.10", seq: 10, at: 10, actor: null, actor_name: "admin", kind: "item_updated", item, data: { fields: [field] },
  });

  it("backs off during discovery and allows Retry after a terminal failure", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const view = listing();
    const read = vi.fn().mockRejectedValueOnce({ code: "rate_limited", retryable: true }).mockRejectedValueOnce({}).mockResolvedValue(["destination"]);
    const add = vi.fn();
    try {
      for (const failed of [true, false]) {
        await view.answer(page([item]));
        const discovery = view.pages.discover(view.signal, read, add);
        await vi.advanceTimersByTimeAsync(999);
        if (failed) expect(read).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(501);
        await discovery;
        expect(view.pages.failed).toBe(failed);
        if (failed) view.pages.invalidate();
      }
      expect(add).toHaveBeenCalledWith(["destination"]);
    } finally { view.pages.dispose(); vi.useRealTimers(); }
  });

  it("replaces a stale cursor when an unseen favorite jumps ahead of it", async () => {
    const view = listing();
    const first = await view.next();
    first.reply.resolve(page([item], "old"));
    await first.reply.promise;
    view.pages.applyBoardEvent(update("tsk_unseen"));
    view.pages.more("active");
    const fresh = await view.next();
    expect(fresh.params).toEqual(query);
    expect(view.ids()).toEqual([item]);
    fresh.reply.resolve(page(["tsk_unseen"], "new"));
    await fresh.reply.promise;
    expect(view.ids()).toEqual(["tsk_unseen"]);
    view.pages.more("active");
    const more = await view.next();
    expect(more.params).toEqual({ ...query, group: "active", after: "new" });
    view.pages.applyBoardEvent({ kind: "item_moved", item } as EventEnvelope);
    view.pages.applyBoardEvent(update("tsk_unseen"));
    more.reply.resolve({ cursor: "board.11", items: [card("stale")] });
    const refresh = await view.next();
    expect(refresh.params).toEqual(query);
    expect(view.ids()).toEqual(["tsk_unseen"]);
    expect(view.merged).not.toContain("stale");
    refresh.reply.resolve(page([item]));
    await refresh.reply.promise;
    expect(view.ids()).toEqual([item]);
    expect(view.calls).toHaveLength(4);
    view.pages.dispose();
  });

  it("restores loaded depth with fresh tokens before swapping a reordered group", async () => {
    const view = listing();
    const first = await view.next();
    first.reply.resolve(page([item], "old"));
    await first.reply.promise;
    view.pages.more("active");
    const second = await view.next();
    second.reply.resolve({ cursor: "board.9", items: [card("tsk_two")], next: "old-tail" });
    await second.reply.promise;

    view.pages.applyBoardEvent(update("tsk_unseen"));
    const refresh = await view.next();
    refresh.reply.resolve({ ...page(["tsk_unseen"], "new"), cursor: "board.10" });
    const refill = await view.next();
    expect(refill.params).toEqual({ ...query, group: "active", after: "new" });
    expect(view.ids()).toEqual([item, "tsk_two"]);
    expect(view.pages.locations.has("tsk_unseen")).toBe(false);
    view.pages.applyBoardEvent({ ...update(item), cursor: "board.11", seq: 11 });
    refill.reply.resolve({ cursor: "board.11", items: [card("obsolete")] });
    const retry = await view.next();
    expect(retry.params).toEqual(query);
    expect(view.ids()).toEqual([item, "tsk_two"]);
    expect(view.merged).not.toContain("obsolete");
    retry.reply.resolve({ ...page(["tsk_unseen"], "retry"), cursor: "board.11" });
    const tail = await view.next();
    expect(tail.params).toEqual({ ...query, group: "active", after: "retry" });
    tail.reply.resolve({ cursor: "board.11", items: [card(item)], next: "new-tail" });
    await tail.reply.promise;
    expect(view.ids()).toEqual(["tsk_unseen", item]);
    expect(view.pages.groups.get("active")?.next).toBe("new-tail");
    expect(view.pages.locations.has("tsk_two")).toBe(false);

    view.pages.invalidate();
    const pending = await view.next();
    pending.reply.resolve(page([item], "refill"));
    const late = await view.next();
    view.pages.load({ ...query, boards: ["brd_a"], all_boards: undefined });
    expect(view.ids()).toBeUndefined();
    late.reply.resolve({ cursor: "board.12", items: [card("stale")] });
    const scoped = await view.next();
    scoped.reply.resolve(page([item], "scoped"));
    await scoped.reply.promise;
    expect(view.ids()).toEqual([item]);
    expect(view.merged).not.toContain("stale");
    view.pages.dispose();
  });

  it.each(["unchanged", "expired", "covered event", "newer event"])("retries a failed refill (%s)", async (scenario) => {
    const view = listing();
    await view.answer(page([item], "old-one"));
    view.pages.more("active");
    await view.answer({ cursor: "board.9", items: [card("old-two")], next: "old-two" });
    view.pages.more("active");
    await view.answer({ cursor: "board.9", items: [card("old-three")] });

    view.pages.invalidate();
    await view.answer(page(["new-one"], "new-two"));
    await view.answer({ cursor: "board.9", items: [card("new-two")], next: "new-three" });
    const failed = await view.next();
    failed.reply.reject(Error("refill failed"));
    await failed.reply.promise.catch(() => undefined);
    expect(view.pages.failed).toBe(true);
    expect(view.ids()).toEqual([item, "old-two", "old-three"]);

    const moved = { ...update("new-two"), kind: "item_moved" };
    if (scenario === "covered event") view.pages.applyBoardEvent({ ...moved, cursor: "board.9", seq: 9 });
    if (scenario === "newer event") view.pages.applyBoardEvent(moved);
    const newer = scenario === "newer event";
    view.pages.retry();
    let retry = await view.next();
    expect(retry.params).toEqual(newer ? query : { ...query, group: "active", after: "new-three" });
    if (scenario === "expired") {
      retry.reply.reject({ code: "snapshot_required" });
      retry = await view.next();
      expect(retry.params).toEqual(query);
    }
    const fresh = newer || scenario === "expired";
    if (fresh) {
      expect(view.ids()).toEqual([item, "old-two", "old-three"]);
      const result = { ...page(["fresh-one", "fresh-two", "fresh-three"]), cursor: "board.10" };
      if (newer) result.groups.push({ key: "done", items: [card("new-two")], total: 1, next: undefined });
      retry.reply.resolve(result);
    } else {
      retry.reply.resolve({ cursor: "board.9", items: [card("new-three")] });
    }
    await retry.reply.promise;
    expect(view.ids()).toEqual(fresh ? ["fresh-one", "fresh-two", "fresh-three"] : ["new-one", "new-two", "new-three"]);
    if (newer) expect(view.pages.groups.get("done")?.rows).toEqual(["new-two"]);
    else expect(view.merged.filter((id) => id === "new-one" || id === "new-two")).toEqual(["new-one", "new-two"]);
    expect(view.pages.failed).toBe(false);
    view.pages.dispose();
  });

  it("resets the restart budget when retrying a failed refill by hand", async () => {
    const view = listing();
    await view.answer(page([item, "tsk_kept"]));
    view.pages.invalidate();
    for (let attempt = 0; attempt < 2; attempt++) {
      await view.answer(page([item], "tail"));
      const tail = await view.next();
      view.pages.applyBoardEvent(update(item));
      tail.reply.resolve({ cursor: "board.10", items: [card("obsolete")] });
      await tail.reply.promise;
    }
    await view.answer(page([item], "tail"));
    const failed = await view.next();
    failed.reply.reject(Error("refill failed"));
    await failed.reply.promise.catch(() => undefined);

    view.pages.retry();
    const retry = await view.next();
    expect(retry.params).toMatchObject({ after: "tail" });
    view.pages.applyBoardEvent(update(item));
    retry.reply.resolve({ cursor: "board.10", items: [card("obsolete")] });
    await retry.reply.promise;
    expect(view.ids()).toEqual([item, "tsk_kept"]);
    const fresh = await view.next();
    expect(fresh.params).toEqual(query);
    fresh.reply.resolve({ ...page(["tsk_kept"]), cursor: "board.10" });
    await fresh.reply.promise;
    expect(view.ids()).toEqual(["tsk_kept"]);
    view.pages.dispose();
  });

  it("refills 250 favorites after a move but yields to Load more after two interrupted restarts", async () => {
    const view = listing();
    const ids = Array.from({ length: 250 }, (_, index) => `tsk_${index}`);
    for (const refresh of [false, true]) {
      if (refresh) view.pages.applyBoardEvent({ ...update("tsk_other"), kind: "item_moved", board: "brd_a" });
      for (let offset = 0; offset < ids.length; offset += 50) {
        if (offset && !refresh) view.pages.more("active");
        const batch = ids.slice(offset, offset + 50);
        const next = `${refresh}:${offset + 50}`;
        await view.answer(offset ? { cursor: "board.9", items: batch.map(card), next } : page(batch, next, 300));
      }
      expect(view.ids()).toEqual(ids);
      expect(view.pages.groups.get("active")?.next).toBe(`${refresh}:250`);
    }
    view.pages.invalidate();
    for (let attempt = 0; attempt < 3; attempt++) {
      await view.answer(page([`tsk_new${attempt}`], `tail${attempt}`));
      view.pages.applyBoardEvent(update("tsk_other"));
      await view.answer({ cursor: "board.10", items: [card("obsolete")] });
    }
    expect(view.ids()).toEqual(["tsk_new2"]);
    view.pages.more("active");
    expect((await view.next()).params).toMatchObject({ after: "tail2" });
    view.pages.dispose();
  });

  it.each(["private change", "status move"])("publishes the last interrupted refill and rechecks a %s", async (change) => {
    const view = listing();
    await view.answer(page([item, "tsk_kept"], "old"));
    view.pages.invalidate();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      for (let attempt = 0; attempt < 3; attempt++) {
        await view.answer(page([item], "tail"));
        if (attempt === 2 && change === "status move") view.pages.applyBoardEvent({ ...update(item), kind: "item_moved" });
        else view.pages.applyBoardEvent(update("tsk_other"));
        if (attempt === 2 && change === "private change") { view.pages.invalidate(true); view.pages.invalidate(); }
        await view.answer({ cursor: "board.10", items: [card("obsolete")] });
      }
      expect(view.ids()).toEqual([item]);
      await vi.advanceTimersByTimeAsync(250);
    } finally { vi.useRealTimers(); }
    const fresh = await view.next();
    expect(fresh.params).toEqual(query);
    view.pages.applyBoardEvent(update(item));
    const result = { ...page(["tsk_kept"], "fresh"), cursor: change === "status move" ? "board.10" : "board.9" };
    if (change === "status move") result.groups.push({ key: "done", items: [card(item)], total: 1, next: undefined });
    fresh.reply.resolve(result);
    await fresh.reply.promise;
    expect(view.ids()).toEqual(["tsk_kept"]);
    if (change === "status move") expect(view.pages.groups.get("done")?.rows).toEqual([item]);
    view.pages.more("active");
    expect((await view.next()).params).toMatchObject({ after: "fresh" });
    view.pages.dispose();
  });

  it("keeps later pages for routine events and until a private refresh commits", async () => {
    const view = listing();
    const client = session();
    const off = client.favorites.observe((ready) => view.pages.invalidate(ready));
    const current = await view.next();
    current.reply.resolve(page([item], "more"));
    await current.reply.promise;
    view.pages.more("active");
    const more = await view.next();
    more.reply.resolve({ cursor: "board.10", items: [card("tsk_more")], next: "next" });
    await more.reply.promise;
    for (const kind of ["comment_added", "label_updated", "member_joined", "item_counters"]) {
      view.pages.applyBoardEvent({ kind, item } as EventEnvelope);
    }
    view.pages.applyBoardEvent(update(item, "title"));
    view.pages.applyBoardEvent({ ...update(item), kind: "item_released", data: { from_status: "active", item: { status_id: "active" } } });
    expect(view.pages.loading).toBe(false);
    expect(view.ids()).toEqual([item, "tsk_more"]);
    client.event();
    const fresh = await view.next();
    expect(view.ids()).toEqual([item, "tsk_more"]);
    fresh.reply.resolve(page([item]));
    await fresh.reply.promise;
    expect(view.ids()).toEqual([item]);
    off();
    client.favorites.dispose();
    view.pages.dispose();
  });

  it("refreshes truncated activity groups for an updated card, not a plain comment", async () => {
    const params = { ...query, order: "updated_desc" };
    const view = listing(params);
    const first = await view.next();
    first.reply.resolve({ ...page([item]), groups_truncated: true });
    await first.reply.promise;
    view.pages.applyBoardEvent({ kind: "comment_added", item } as EventEnvelope);
    expect(view.pages.loading).toBe(false);
    view.pages.applyBoardEvent(update("tsk_other", "title"));
    expect((await view.next()).params).toEqual(params);
    view.pages.dispose();
  });

  it("coalesces changes during a rate-limited continuation without bypassing the wait", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const view = listing();
    try {
      const first = await view.next();
      first.reply.resolve(page([item], "old"));
      await first.reply.promise;
      view.pages.more("active");
      const more = await view.next();
      more.reply.reject({ code: "rate_limited", retryable: true });
      await vi.advanceTimersByTimeAsync(500);
      view.pages.applyBoardEvent({ kind: "label_deleted" } as EventEnvelope);
      view.pages.applyBoardEvent(update(item));
      view.pages.applyBoardEvent(update("tsk_unseen"));
      await vi.advanceTimersByTimeAsync(499);
      expect(view.calls).toHaveLength(2);
      expect(view.ids()).toEqual([item]);
      await vi.advanceTimersByTimeAsync(501);
      const fresh = await view.next();
      expect(fresh.params).toEqual(query);
      fresh.reply.resolve(page(["tsk_unseen"]));
      await vi.advanceTimersByTimeAsync(5000);
      expect(view.ids()).toEqual(["tsk_unseen"]);
      expect(view.calls).toHaveLength(3);
    } finally {
      view.pages.dispose();
      vi.useRealTimers();
    }
  });

  it("keeps the page loading through a rate limit until the retry succeeds", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const view = listing();
    try {
      const first = await view.next();
      first.reply.reject({ code: "rate_limited", retryable: true });
      await vi.advanceTimersByTimeAsync(999);
      expect(view.calls).toHaveLength(1);
      expect(view.pages).toMatchObject({ loading: true, failed: false });
      await vi.advanceTimersByTimeAsync(501);
      expect(view.calls).toHaveLength(2);
      const retry = await view.next();
      expect(retry.params).toEqual(query);
      retry.reply.resolve(page([item]));
      await retry.reply.promise;
      expect(view.ids()).toEqual([item]);
      expect(view.pages).toMatchObject({ loading: false, failed: false });
    } finally {
      view.pages.dispose();
      vi.useRealTimers();
    }
  });

  it("uses only accepted page IDs in server order and ignores unrelated updates", async () => {
    const view = listing();
    const first = await view.next();
    expect(first.params).toEqual(query);
    first.reply.resolve(page(["third", "deleted", "first"], "more"));
    await first.reply.promise;
    view.pages.applyBoardEvent(update("other", "labels"));
    expect(view.ids()).toEqual(["third", "first"]);
    view.pages.more("active");
    view.pages.more("active");
    const more = await view.next();
    expect(more.params).toEqual({ ...query, group: "active", after: "more" });
    more.reply.resolve({ cursor: "board.10", items: [card("first"), card("second")] });
    await more.reply.promise;
    expect(view.ids()).toEqual(["third", "first", "second"]);
    expect(view.calls).toHaveLength(2);
    view.pages.applyBoardEvent(update("other"));
    expect(view.pages.loading).toBe(false);
    view.pages.applyBoardEvent(update("first"));
    expect((await view.next()).params).toEqual(query);
    view.pages.dispose();
  });

  it("accepts item and group events already in the board snapshot without another read", async () => {
    const view = listing();
    const first = await view.next();
    view.pages.applyBoardEvent(update(item));
    view.pages.applyBoardEvent({ ...update(item), kind: "column_reranked" });
    view.pages.applyBoardEvent({ ...update(item, "slug"), kind: "board_updated" });
    first.reply.resolve({ ...page([item], "next"), cursor: "board.10" });
    await first.reply.promise;
    await Promise.resolve();
    expect(view.ids()).toEqual([item]);
    expect(view.pages.loading).toBe(false);
    expect(view.calls).toHaveLength(1);
    view.pages.dispose();
  });

  it("shows the first page during newer activity and coalesces a background refresh", async () => {
    const view = listing();
    const first = await view.next();
    view.pages.applyBoardEvent(update(item));
    view.pages.applyBoardEvent({ ...update(item), cursor: "board.8", seq: 8 });
    first.reply.resolve(page([item], "old"));
    const refresh = await view.next();
    expect(view.ids()).toEqual([item]);
    expect(view.pages.loading).toBe(false);
    view.pages.more("active");
    view.pages.applyBoardEvent({ ...update(item), kind: "column_reranked" });
    refresh.reply.resolve({ ...page(["tsk_new"], "fresh"), cursor: "board.11" });
    await refresh.reply.promise;
    await Promise.resolve();
    expect(view.calls).toHaveLength(2);
    expect(view.ids()).toEqual(["tsk_new"]);
    view.pages.dispose();
  });

  it.each([
    { kind: "item_moved", item } as EventEnvelope,
    { ...update(item), cursor: "other.1", seq: 1 },
  ])("publishes and refreshes a page when an event has no comparable sequence: %o", async (event) => {
    const view = listing();
    const first = await view.next();
    view.pages.applyBoardEvent(event);
    first.reply.resolve(page([item], "stale"));
    const current = await view.next();
    expect(current.params).toEqual(query);
    expect(view.merged).toEqual([item]);
    expect(view.ids()).toEqual([item]);
    view.pages.applyBoardEvent(update("prj_other"));
    current.reply.resolve(page([item], "fresh"));
    await current.reply.promise;
    expect(view.ids()).toEqual([item]);
    expect(view.pages.groups.get("active")?.next).toBe("fresh");
    view.pages.dispose();
  });

  it("discards an old continuation on scope loss and a first page after disposal", async () => {
    const view = listing();
    const first = await view.next();
    first.reply.resolve(page([item], "old"));
    await first.reply.promise;
    view.pages.more("active");
    const stale = await view.next();
    view.pages.load({ boards: [], filter: query.filter, kind: query.kind, order: query.order });
    expect(view.pages.groups.size).toBe(0);
    stale.reply.resolve({ cursor: "board.11", items: [card("lost")] });
    await stale.reply.promise;
    expect(view.pages.groups.size).toBe(0);
    expect(view.calls).toHaveLength(2);
    view.pages.load(query);
    const late = await view.next();
    view.pages.dispose();
    late.reply.resolve(page(["late"]));
    await late.reply.promise;
    expect(view.merged).toEqual([item]);
    expect(view.pages.groups.size).toBe(0);
  });

  it("blocks old pages until the private snapshot and rejects a late result after replacement", async () => {
    const view = listing();
    const client = session();
    const old = await view.next();
    const off = client.favorites.observe((ready) => view.pages.invalidate(ready));
    client.reset();
    expect(view.pages.groups.size).toBe(0);
    client.reload();
    const current = await view.next();
    current.reply.resolve(page(["new"]));
    await current.reply.promise;
    old.reply.resolve(page(["old"]));
    await old.reply.promise;
    expect(view.ids()).toEqual(["new"]);
    expect(view.merged).toEqual(["new"]);
    client.favorites.dispose();
    expect(view.pages.groups.size).toBe(0);
    off();
    view.pages.dispose();
  });
});
