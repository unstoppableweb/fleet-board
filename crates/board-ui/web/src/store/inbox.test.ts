import { describe, expect, it } from "vitest";
import { ApiError } from "../api/client";
import type { InboxEventEnvelope, MessageSummary, MethodName, ParamsOf, Rpc } from "../api/types";
import { InboxStore } from "./inbox";
import { InboxController } from "./inboxController";
import { inboxDetails } from "./inboxDetails";
import { inboxList } from "./inboxList";

const store = "dbs_a";
const cursor = (seq: number, storeId = store): string => `${storeId}.${seq}.t${seq}`;

function message(id: string, created: number, read?: number, extra: Partial<MessageSummary> = {}): MessageSummary {
  return {
    id,
    recipient: "agt_me",
    sender: "system",
    kind: "notification",
    topic: "comment",
    subject: `subject ${id}`,
    created_at: created,
    ...(read !== undefined ? { read_at: read } : {}),
    ...extra,
  };
}

function received(seq: number, m: MessageSummary, storeId = store): InboxEventEnvelope {
  return { cursor: cursor(seq, storeId), seq, at: m.created_at, kind: "message_received", data: { message: m } };
}

function read(seq: number, ids: string[]): InboxEventEnvelope {
  return { cursor: cursor(seq), seq, at: 1000 + seq, kind: "messages_read", data: { ids } };
}

function removed(seq: number, ids: string[], reason = "expired"): InboxEventEnvelope {
  return { cursor: cursor(seq), seq, at: 1000 + seq, kind: "messages_removed", data: { ids, reason } };
}

function fresh(seq = 0) {
  const c = new InboxController((() => Promise.reject(new Error("unused"))) as Rpc);
  const l = inboxList(c);
  c.store.reset(cursor(seq));
  return { c, s: c.store, l };
}

describe("InboxStore", () => {
  it("orders unread first, then newest first", () => {
    const { l } = fresh();
    l.applyPage([message("msg_old_unread", 10), message("msg_new_read", 50, 60), message("msg_new_unread", 40), message("msg_old_read", 5, 6)]);
    expect(l.list().map((m) => m.id)).toEqual(["msg_new_unread", "msg_old_unread", "msg_new_read", "msg_old_read"]);
  });

  it("applies events in private seq order and ignores duplicates", () => {
    const { c, s, l } = fresh(3);
    s.setUnread(0);
    c.applyEvent(received(4, message("msg_a", 100)));
    expect(s.unread).toBe(1);
    expect(l.get("msg_a")?.id).toBe("msg_a");
    // A replay after a reconnect: same seq, and anything at or below the resume point.
    expect(s.applyEvent(received(4, message("msg_a", 100)))).toBe("duplicate");
    expect(s.applyEvent(received(2, message("msg_old", 1)))).toBe("duplicate");
    expect(s.unread).toBe(1);
    expect(l.get("msg_old")).toBeUndefined();
    expect(s.seq).toBe(4);
    expect(s.cursor).toBe(cursor(4));
    const change = { cursor: cursor(5), seq: 5, at: 5, kind: "favorites_changed", data: {} };
    expect(s.applyEvent(change)).toBe("applied");
    expect(s.applyEvent(change)).toBe("duplicate");
    expect(s.unread).toBe(1);
    c.dispose();
  });

  it("follows messages_read, counting each id down once", () => {
    const { c, s, l } = fresh();
    l.applyPage([message("msg_a", 1), message("msg_b", 2)]);
    s.setUnread(3);
    c.applyEvent(read(1, ["msg_a", "msg_unloaded"]));
    expect(l.get("msg_a")?.read_at).toBe(1001);
    expect(s.unread).toBe(1);
    // This tab's own read answer reports msg_a too: no second count-down.
    l.markRead(["msg_a"], 5);
    expect(s.unread).toBe(1);
    expect(l.list().map((m) => m.id)).toEqual(["msg_b", "msg_a"]);
    c.dispose();
  });

  it("a page never un-reads a message nor brings back a removed one", () => {
    const { c, s, l } = fresh();
    l.applyPage([message("msg_a", 1), message("msg_b", 2)]);
    s.setUnread(2);
    c.applyEvent(read(1, ["msg_a"]));
    c.applyEvent(removed(2, ["msg_b"], "superseded"));
    // A page that was read before those events lands late.
    l.applyPage([message("msg_a", 1), message("msg_b", 2), message("msg_c", 3)]);
    expect(l.get("msg_a")?.read_at).toBeDefined();
    expect(l.isRemoved("msg_b")).toBe(true);
    expect(l.get("msg_b")).toBeUndefined();
    expect(l.list().map((m) => m.id)).toEqual(["msg_c", "msg_a"]);
    // Pages show state; they do not change the count.
    expect(s.unread).toBe(0);
    c.dispose();
  });

  it("an event read before a page keeps the page's message read", () => {
    const { c, s, l } = fresh();
    s.setUnread(1);
    c.applyEvent(read(1, ["msg_late"]));
    l.applyPage([message("msg_late", 1)]);
    expect(l.get("msg_late")?.read_at).toBe(1001);
    expect(s.unread).toBe(0);
    c.dispose();
  });

  it("a received message already listed by a page is not duplicated", () => {
    const { c, l } = fresh();
    l.applyPage([message("msg_a", 1)]);
    c.applyEvent(received(1, message("msg_a", 1)));
    expect(l.size).toBe(1);
    c.dispose();
  });

  it("skips unknown kinds while advancing the cursor, and flags a foreign store", () => {
    const s = new InboxStore();
    s.reset(cursor(0));
    expect(s.applyEvent({ cursor: cursor(1), seq: 1, at: 1, kind: "delivery_failed", data: {} })).toBe("skipped");
    expect(s.seq).toBe(1);
    expect(s.applyEvent(received(2, message("msg_x", 1), "dbs_other"))).toBe("foreign");
    expect(s.seq).toBe(1);
  });

  it("reset forgets everything", () => {
    const { c, s, l } = fresh();
    l.applyPage([message("msg_a", 1)]);
    c.applyEvent(read(1, ["msg_a"]));
    s.reset(cursor(9, "dbs_b"));
    expect(l.size).toBe(0);
    expect(l.isRead("msg_a")).toBe(false);
    expect(s.storeId).toBe("dbs_b");
    expect(s.seq).toBe(9);
    expect(s.unread).toBe(0);
    c.dispose();
  });
});

interface PendingCall {
  method: MethodName;
  params: unknown;
  resolve: (value: unknown) => void;
  reject: (error: unknown) => void;
}

function deferredRpc(): { rpc: Rpc; calls: PendingCall[]; answer: (method: MethodName, value: unknown) => Promise<void>; fail: (method: MethodName, error: unknown) => Promise<void> } {
  const calls: PendingCall[] = [];
  const rpc: Rpc = <M extends MethodName>(method: M, params: ParamsOf<M>) =>
    new Promise((resolve, reject) => {
      calls.push({ method, params, resolve: (value) => resolve(value as Awaited<ReturnType<Rpc>>), reject });
    }) as ReturnType<Rpc>;
  const take = (method: MethodName): PendingCall => {
    const at = calls.findIndex((call) => call.method === method);
    const call = calls[at];
    if (call === undefined) throw new Error(`no pending ${method} call (pending: ${calls.map((c) => c.method).join(", ")})`);
    calls.splice(at, 1);
    return call;
  };
  const settle = async (): Promise<void> => {
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
  };
  return {
    rpc,
    calls,
    answer: async (method, value) => {
      take(method).resolve(value);
      await settle();
    },
    fail: async (method, error) => {
      take(method).reject(error);
      await settle();
    },
  };
}

function timers(): { setTimer: (fn: () => void, ms: number) => unknown; clearTimer: (handle: unknown) => void; run: () => void; pending: () => number } {
  const queue = new Map<number, () => void>();
  let next = 0;
  return {
    setTimer: (fn) => {
      next += 1;
      queue.set(next, fn);
      return next;
    },
    clearTimer: (handle) => void queue.delete(handle as number),
    run: () => {
      const fns = [...queue.values()];
      queue.clear();
      for (const fn of fns) fn();
    },
    pending: () => queue.size,
  };
}

describe("InboxController", () => {
  async function loaded(unread: MessageSummary[] = [], counts = unread.length) {
    const r = deferredRpc();
    const t = timers();
    const reloads: string[] = [];
    const c = new InboxController(r.rpc, { setTimer: t.setTimer, clearTimer: t.clearTimer, now: () => 5000 });
    const l = inboxList(c, 2);
    c.onReloaded((at) => reloads.push(at));
    void c.load();
    await r.answer("list_inbox", { items: unread, next: "page2", cursor: cursor(3) });
    await r.answer("inbox_counts", { unread: counts });
    return { r, t, c, l, reloads };
  }

  it("advances the private cursor without a message or count refresh for favorites", async () => {
    const item = message("msg_a", 2);
    const { c: controller, l: list, t: timers, r: wire } = await loaded([item], 7);
    controller.applyEvent({ cursor: cursor(4), seq: 4, at: 4, kind: "favorites_changed", data: {} });
    expect(controller.store.cursor).toBe(cursor(4));
    expect(list.list()).toEqual([item]);
    expect(controller.store.unread).toBe(7);
    expect(timers.pending()).toBe(0);
    expect(wire.calls).toHaveLength(0);
  });

  it("lists unread first, counts, and streams from the list's cursor", async () => {
    const { r, c, l, reloads } = await loaded([message("msg_a", 2), message("msg_b", 1)], 7);
    expect(reloads).toEqual([cursor(3)]);
    expect(c.store.unread).toBe(7);
    expect(l.list().map((m) => m.id)).toEqual(["msg_a", "msg_b"]);
    expect(r.calls).toHaveLength(0);

    // Paging: the rest of the unread messages, then every message.
    void l.loadMore();
    expect(r.calls[0]?.params).toEqual({ unread_only: true, limit: 2, after: "page2" });
    await r.answer("list_inbox", { items: [message("msg_c", 0)], cursor: cursor(3) });
    expect(r.calls[0]?.params).toEqual({ limit: 2 });
    await r.answer("list_inbox", { items: [message("msg_a", 2), message("msg_r", 9, 10)], cursor: cursor(3) });
    expect(l.hasMore).toBe(false);
    expect(l.list().map((m) => m.id)).toEqual(["msg_a", "msg_b", "msg_c", "msg_r"]);
  });

  it("applies events that arrive before the first list read answers without loss or double count", async () => {
    const r = deferredRpc();
    const t = timers();
    const c = new InboxController(r.rpc, { setTimer: t.setTimer, clearTimer: t.clearTimer, now: () => 5000 });
    void c.load();
    expect(r.calls[0]?.params).toEqual({ unread_only: true, limit: 1 });
    // Startup limit-1 snapshot at seq 3 returns the newest unread row and a next token.
    await r.answer("list_inbox", { items: [message("msg_read_in_flight", 20)], next: "u1", cursor: cursor(3) });
    await r.answer("inbox_counts", { unread: 2 });

    const l = inboxList(c, 2);
    l.activate();
    expect(r.calls.map((call) => call.method)).toEqual(["list_inbox"]);
    expect(r.calls[0]?.params).toEqual({ unread_only: true, limit: 2 });

    // Events arrive on the stream while the first unread page is in flight,
    // including a superseded digest removal paired with its replacement digest.
    c.applyEvent(received(4, message("msg_live", 40)));
    c.applyEvent(read(5, ["msg_read_in_flight"]));
    c.applyEvent(removed(6, ["msg_digest"], "superseded"));
    c.applyEvent(received(7, message("msg_digest_new", 50, undefined, { topic: "overflow" })));
    expect(c.store.unread).toBe(2);

    // The first unread page answers from the seq 3 snapshot (two unread rows, no next token).
    await r.answer("list_inbox", {
      items: [message("msg_read_in_flight", 20), message("msg_digest", 15, undefined, { topic: "overflow" })],
      cursor: cursor(3),
    });

    expect(l.list().map((m) => m.id)).toEqual(["msg_digest_new", "msg_live", "msg_read_in_flight"]);
    expect(l.get("msg_read_in_flight")?.read_at).toBe(1005);
    expect(l.get("msg_digest")).toBeUndefined();
    expect(l.isRemoved("msg_digest")).toBe(true);
    expect(c.store.unread).toBe(2);

    // The first history page has no after token and returns the top two rows at seq 7.
    expect(r.calls.map((call) => call.method)).toEqual(["list_inbox"]);
    expect(r.calls[0]?.params).toEqual({ limit: 2 });
    await r.answer("list_inbox", {
      items: [message("msg_digest_new", 50, undefined, { topic: "overflow" }), message("msg_live", 40)],
      next: "hist2",
      cursor: cursor(7),
    });
    expect(l.list().map((m) => m.id)).toEqual(["msg_digest_new", "msg_live", "msg_read_in_flight"]);
    expect(l.size).toBe(3);
    expect(c.store.unread).toBe(2);

    // A follow-up history page with after returns only rows at lower timestamps at seq 7.
    void l.loadMore();
    expect(r.calls[0]?.params).toEqual({ limit: 2, after: "hist2" });
    await r.answer("list_inbox", {
      items: [message("msg_read_in_flight", 20, 1005), message("msg_history", 10, 500)],
      cursor: cursor(7),
    });
    expect(l.list().map((m) => m.id)).toEqual(["msg_digest_new", "msg_live", "msg_read_in_flight", "msg_history"]);
    expect(l.size).toBe(4);
    expect(l.hasMore).toBe(false);
    expect(c.store.unread).toBe(2);
    c.dispose();
  });

  it("confirms the count after a burst of events and drops a count older than an event", async () => {
    const { r, t, c } = await loaded([], 0);
    c.applyEvent(received(4, message("msg_new", 100)));
    expect(c.store.unread).toBe(1);
    expect(t.pending()).toBe(1);
    t.run();
    expect(r.calls.map((call) => call.method)).toEqual(["inbox_counts"]);
    // Another event lands while the confirmation is in flight: its answer is stale.
    c.applyEvent(received(5, message("msg_newer", 101)));
    await r.answer("inbox_counts", { unread: 1 });
    expect(c.store.unread).toBe(2);
    t.run();
    await r.answer("inbox_counts", { unread: 2 });
    expect(c.store.unread).toBe(2);
  });

  it("takes X-Board-Unread only from requests sent after the last event", async () => {
    let sent = 10;
    const r = deferredRpc();
    const t = timers();
    const c = new InboxController(r.rpc, { sent: () => sent, setTimer: t.setTimer, clearTimer: t.clearTimer });
    void c.load();
    await r.answer("list_inbox", { items: [], cursor: cursor(0) });
    await r.answer("inbox_counts", { unread: 0 });
    c.applyEvent(received(1, message("msg_a", 1)));
    c.unreadFromHeader(0, 10); // sent before the event
    expect(c.store.unread).toBe(1);
    sent = 11;
    c.unreadFromHeader(4, 11);
    expect(c.store.unread).toBe(4);
  });

  it("opening a message reads it and counts it down once, even when the event follows", async () => {
    const { r, c } = await loaded([message("msg_a", 2)], 1);
    const opening = inboxDetails(c).open("msg_a");
    expect(r.calls[0]?.params).toEqual({ ids: ["msg_a"] });
    await r.answer("read_messages", {
      messages: [{ ...message("msg_a", 2, 3000), body: "<script>x</script>" }],
      cursor: "dbs_a.9.x",
      inbox_cursor: cursor(4),
      replayed: false,
    });
    await opening;
    expect(inboxDetails(c).message("msg_a")?.body).toBe("<script>x</script>");
    expect(c.store.unread).toBe(0);
    c.applyEvent(read(4, ["msg_a"]));
    expect(c.store.unread).toBe(0);
    // Reopening a read message changes nothing (no inbox_cursor).
    void inboxDetails(c).open("msg_a");
    await r.answer("read_messages", { messages: [{ ...message("msg_a", 2, 3000), body: "b" }], cursor: "dbs_a.9.x", replayed: false });
    expect(c.store.unread).toBe(0);
  });

  it.each(["reset", "store change"] as const)("recovery from %s invalidates cached and pending reads", async (reason) => {
    const ref = { board: "work", item: "tsk_a" };
    const cached = { ...message("msg_cached", 2, 3000, { ref }), body: "Cached message" };
    const { r, c } = await loaded([message("msg_a", 2)], 1);
    const opening = inboxDetails(c).open(cached.id);
    await r.answer("read_messages", { messages: [cached] });
    await opening;
    expect(inboxDetails(c).message(cached.id)).toEqual(cached);

    const pendingOpen = inboxDetails(c).open(cached.id);
    const pendingLink = inboxDetails(c).refLink(ref);
    await r.answer("get_item", { item: { board_id: "work", number: 4, title: "Current title" } });
    const epoch = c.accessEpoch;
    const observed: { epoch: number; body?: string }[] = [];
    const unsubscribe = c.store.subscribe(() => observed.push({ epoch: c.accessEpoch, body: inboxDetails(c).message(cached.id)?.body }));
    const storeId = reason === "reset" ? store : "dbs_other";
    c.applyEvent({ cursor: cursor(5, storeId), seq: 5, at: 5, kind: reason === "reset" ? "reset" : "message_received", data: {} });
    unsubscribe();
    expect(observed, "recovery publishes the cleared cache before the list answers").toEqual([{ epoch: epoch + 1, body: undefined }]);
    expect(inboxDetails(c).message(cached.id)).toBeUndefined();

    await r.answer("read_messages", { messages: [cached] });
    expect(await pendingOpen).toBeUndefined();
    await r.answer("get_board", { board: { slug: "work" } });
    expect(await pendingLink).toBeNull();
    await r.answer("list_inbox", { items: [], cursor: cursor(6, storeId) });
    await r.answer("inbox_counts", { unread: 0 });
    expect(c.store.storeId).toBe(storeId);
    expect(inboxDetails(c).message(cached.id)).toBeUndefined();
  });

  it("a rejected read from before recovery cannot clear the newer cached body", async () => {
    const { r, c } = await loaded();
    const stale = inboxDetails(c).open("msg_a");
    const denied = new ApiError({ code: "forbidden", message: "access denied", retryable: false }, 403);
    const rejection = expect(stale).rejects.toBe(denied);
    const [staleRead] = r.calls.splice(0, 1);
    expect(staleRead?.method).toBe("read_messages");
    c.applyEvent({ cursor: cursor(5), seq: 5, at: 5, kind: "reset", data: {} });
    await r.answer("list_inbox", { items: [], cursor: cursor(6), next: "history" });
    await r.answer("inbox_counts", { unread: 0 });
    const fresh = inboxDetails(c).open("msg_a");
    await r.answer("read_messages", { messages: [{ ...message("msg_a", 2, 3000), body: "Current body" }] });
    await fresh;

    staleRead?.reject(denied);
    await rejection;
    expect(inboxDetails(c).message("msg_a")?.body).toBe("Current body");
    c.applyEvent(removed(7, ["msg_a"]));
    expect(inboxDetails(c).message("msg_a")).toBeUndefined();
  });

  it("membership removal during reload invalidates a body re-read while the list is pending", async () => {
    const { r, c } = await loaded();
    const reload = c.load();
    const opening = inboxDetails(c).open("msg_a");
    await r.answer("read_messages", { messages: [{ ...message("msg_a", 2, 3000), body: "Re-read body" }] });
    await opening;
    expect(inboxDetails(c).message("msg_a")?.body).toBe("Re-read body");

    const epoch = c.accessEpoch;
    const observed: { epoch: number; body?: string }[] = [];
    const unsubscribe = c.store.subscribe(() => observed.push({ epoch: c.accessEpoch, body: inboxDetails(c).message("msg_a")?.body }));
    c.applyEvent(received(4, message("msg_access", 4, undefined, { topic: "member_removed" })));
    unsubscribe();
    expect(observed).toEqual([{ epoch: epoch + 1, body: undefined }]);
    expect(inboxDetails(c).message("msg_a")).toBeUndefined();
    await r.answer("list_inbox", { items: [], cursor: cursor(4), next: "history" });
    await reload;
    await r.answer("inbox_counts", { unread: 0 });
  });

  it.each(["get_item", "get_board"] as const)("membership removal invalidates cached and pending reads during %s", async (step) => {
    const ref = { board: "work", item: "tsk_a" };
    const cached = { ...message("msg_cached", 2, 2000, { ref }), body: "Cached message" };
    const late = { ...message("msg_late", 1, 2000, { ref }), body: "Pending message" };
    const { r, c } = await loaded([], 0);
    const opening = inboxDetails(c).open(cached.id);
    await r.answer("read_messages", { messages: [cached] });
    await opening;

    const link = inboxDetails(c).refLink(ref);
    const item = { item: { board_id: "work", number: 4, title: "Current title" } };
    if (step === "get_board") await r.answer("get_item", item);
    const pending = inboxDetails(c).open(late.id);
    const event = received(4, message("msg_access", 4, undefined, { topic: "member_removed", ref: { board: "work" } }));
    const epoch = c.accessEpoch;
    const published: (MessageSummary | undefined)[] = [];
    const unsubscribe = c.store.subscribe(() => published.push(inboxDetails(c).message(cached.id)));
    c.applyEvent(event);
    unsubscribe();
    expect.soft(published, "the removal is published with the cache already cleared").toEqual([undefined]);
    expect(c.accessEpoch).toBe(epoch + 1);

    await r.answer("read_messages", { messages: [late] });
    expect(await pending).toBeUndefined();
    expect(inboxDetails(c).message(late.id)).toBeUndefined();
    if (step === "get_item") {
      await r.answer("get_item", item);
      expect(r.calls.some((call) => call.method === "get_board")).toBe(false);
    } else {
      await r.answer("get_board", { board: { slug: "work" } });
    }
    expect(await link).toBeNull();

    const reopened = inboxDetails(c).open(cached.id);
    await r.answer("read_messages", { messages: [{ ...cached, ref: undefined }] });
    expect((await reopened)?.ref).toBeUndefined();
    const freshEpoch = c.accessEpoch;
    c.applyEvent(event);
    expect(c.accessEpoch).toBe(freshEpoch);
    expect(inboxDetails(c).message(cached.id)?.body).toBe("Cached message");
  });

  it("a failed first history page stays retryable", async () => {
    const r = deferredRpc();
    const t = timers();
    const c = new InboxController(r.rpc, { setTimer: t.setTimer, clearTimer: t.clearTimer, now: () => 5000 });
    const l = inboxList(c, 2);
    void c.load();
    // No unread messages: the list goes straight on to the read ones.
    await r.answer("list_inbox", { items: [], cursor: cursor(3) });
    await r.fail("list_inbox", { code: "unavailable", message: "busy", retryable: true });
    expect(l.size).toBe(0);
    expect(l.pageFailed).toBe(true);
    expect(l.hasMore).toBe(true);
    void l.loadMore();
    expect(r.calls.find((call) => call.method === "list_inbox")?.params).toEqual({ limit: 2 });
  });

  it("mark all read counts down the ids it changed", async () => {
    const { r, c, l } = await loaded([message("msg_a", 2), message("msg_b", 1)], 3);
    void inboxDetails(c).markAllRead();
    expect(r.calls[0]?.params).toEqual({ all: true });
    await r.answer("mark_read", { ids: ["msg_a", "msg_b", "msg_unloaded"], cursor: "dbs_a.9.x", inbox_cursor: cursor(4), replayed: false });
    expect(c.store.unread).toBe(0);
    expect(l.list().every((m) => m.read_at !== undefined)).toBe(true);
    c.applyEvent(read(4, ["msg_a", "msg_b", "msg_unloaded"]));
    expect(c.store.unread).toBe(0);

    const pending = inboxDetails(c).markAllRead();
    void c.load();
    await r.answer("list_inbox", { items: [message("msg_new", 7)], next: "page2", cursor: cursor(6) });
    await r.answer("inbox_counts", { unread: 1 });
    await r.answer("mark_read", { ids: ["msg_new"], cursor: "dbs_a.8.x", inbox_cursor: cursor(5), replayed: false });
    await pending;
    expect(c.store.unread).toBe(1);
    expect(l.isRead("msg_new")).toBe(false);
  });

  it("an event from another store re-lists and restreams", async () => {
    const { r, c, l, reloads } = await loaded([message("msg_a", 2)], 1);
    c.applyEvent(received(1, message("msg_x", 1), "dbs_new"));
    await r.answer("list_inbox", { items: [message("msg_y", 1)], next: "page2", cursor: cursor(2, "dbs_new") });
    expect(reloads).toEqual([cursor(3), cursor(2, "dbs_new")]);
    expect(c.store.storeId).toBe("dbs_new");
    expect(l.list().map((m) => m.id)).toEqual(["msg_y"]);
  });

  it("a reset drops a page that was in flight", async () => {
    const { r, c, l } = await loaded([message("msg_a", 2)], 1);
    void l.loadMore();
    void c.load();
    // The reset's list answers first; then the stale page lands.
    const stale = r.calls.findIndex((call) => (call.params as { after?: string }).after === "page2");
    const [old] = r.calls.splice(stale, 1);
    await r.answer("list_inbox", { items: [], cursor: cursor(5) });
    old?.resolve({ items: [message("msg_stale", 1)], cursor: cursor(3) });
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
    expect(l.get("msg_stale")).toBeUndefined();
    // Paging still works after the reset: the reloaded list had no unread
    // page left, so it goes on with the read messages at once.
    expect(r.calls.find((call) => call.method === "list_inbox")?.params).toEqual({ limit: 2 });
  });

  it("a failed load retries with backoff; dispose cancels it", async () => {
    const r = deferredRpc();
    const t = timers();
    const c = new InboxController(r.rpc, { setTimer: t.setTimer, clearTimer: t.clearTimer });
    void c.load();
    await r.fail("list_inbox", { code: "unavailable" });
    expect(t.pending()).toBe(1);
    c.dispose();
    expect(t.pending()).toBe(0);
  });

  it("names senders once, and system as system", async () => {
    const { r, c } = await loaded([], 0);
    expect(inboxDetails(c).senderName("system")).toBe("system");
    expect(inboxDetails(c).senderName("agt_bob")).toBeUndefined();
    expect(inboxDetails(c).senderName("agt_bob")).toBeUndefined();
    expect(r.calls.filter((call) => call.method === "get_agent")).toHaveLength(1);
    await r.answer("get_agent", { agent: { id: "agt_bob", name: "bob" } });
    expect(inboxDetails(c).senderName("agt_bob")).toBe("@bob");

    const other = await loaded([], 0);
    expect(inboxDetails(other.c).senderName("agt_bob")).toBeUndefined();
    await other.r.fail("get_agent", { code: "not_found" });
    expect(inboxDetails(other.c).senderName("agt_bob")).toBe("agt_bob");
    expect(inboxDetails(c).senderName("agt_bob")).toBe("@bob");
  });
});

describe("Inbox reference links", () => {
  const rpcFor = (items: Record<string, { number: number } | null>): Rpc =>
    (async (method: MethodName, params: unknown) => {
      if (method === "get_board") return { board: { slug: "web" } };
      if (method === "get_item") {
        const found = items[(params as ParamsOf<"get_item">).item];
        if (!found) throw Object.assign(new Error("gone"), { code: "not_found" });
        return { item: found };
      }
      throw new Error(`unexpected ${method}`);
    }) as Rpc;

  it("links a message about an item to that item's detail panel, in its kind's view", async () => {
    const details = inboxDetails(new InboxController(rpcFor({ tsk_a: { number: 4 }, prj_b: { number: 1 } })));
    expect(await details.refLink({ board: "brd_x", item: "tsk_a" })).toEqual({ href: "#/b/brd_x/i/4", label: "web#4" });
    expect(await details.refLink({ board: "brd_x", item: "prj_b" })).toEqual({ href: "#/b/brd_x/projects/i/1", label: "web#1" });
  });

  it("links a moved task on its current board, never the message's board with the new number", async () => {
    // A notice recorded on intake about intake#3; the task has since moved to web#42.
    const slugs: Record<string, string> = { brd_intake: "intake", brd_web: "web" };
    const rpc = (async (method: MethodName, params: unknown) => {
      if (method === "get_board") return { board: { slug: slugs[(params as ParamsOf<"get_board">).board] } };
      if (method === "get_item") return { item: { id: "tsk_a", board_id: "brd_web", number: 42 } };
      throw new Error(`unexpected ${method}`);
    }) as Rpc;
    const details = inboxDetails(new InboxController(rpc));
    expect(await details.refLink({ board: "brd_intake", item: "tsk_a" })).toEqual({ href: "#/b/brd_web/i/42", label: "web#42" });
  });

  it("falls back to the board view when the item is gone, or there is none", async () => {
    const details = inboxDetails(new InboxController(rpcFor({ tsk_gone: null })));
    expect(await details.refLink({ board: "brd_x", item: "tsk_gone" })).toEqual({ href: "#/b/brd_x", label: "web" });
    expect(await details.refLink({ board: "brd_x" })).toEqual({ href: "#/b/brd_x", label: "web" });
  });

  it.each([
    new ApiError({ code: "unavailable", message: "try later", retryable: true }, 503),
    new ApiError({ code: "forbidden", message: "access denied", retryable: false }, 403),
    new Error("network unavailable"),
  ])("omits the title when the current board cannot be resolved: %s", async (error) => {
    const rpc = (async (method: MethodName) => {
      if (method === "get_item") return { item: { board_id: "home", number: 4, title: "Item title" } };
      if (method === "get_board") throw error;
      throw new Error(`unexpected ${method}`);
    }) as Rpc;
    const link = await inboxDetails(new InboxController(rpc)).refLink({ item: "tsk_a" });
    expect(link?.title, "the title requires a resolved board").toBeUndefined();
    expect(link).toMatchObject({ href: "#/b/home/i/4", label: "home#4" });
  });
});
