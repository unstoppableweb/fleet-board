import { saveInstructions } from "./boardWrites";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot } from "solid-js";
import type { Attachment, Comment, Cursor, EventEnvelope, ItemCard, ItemDetail, MethodName, Paged, Rpc, UploadMeta } from "../api/types";
import { ApiError } from "../api/client";
import { ItemStore, MAX_EARLY } from "./item";
import { TaskRefs } from "./taskRefs";
import { inlineText, parseMarkdown } from "../markdown";
import { taskRefPass } from "../taskRefPass";
import { COMMENT_PAGE, HISTORY_PAGE, ItemController, MAX_PENDING, PROJECT_COMMENT_PAGE, PROJECT_HISTORY_PAGE, ReloadPendingError, type AttachmentTransport } from "./itemController";
import { DraftKey } from "../draftKey";
import { askQuestion, blankAfterSave, editReplyDraft, saveReplyDraft, sendQuickReply, waitIdentity } from "./quickReply";
import { waitClearAction, type ClearWaitTarget } from "./clearWait";
import { replyDrafts } from "../views/waitingState";
import type { ThreadEnv } from "../views/threadRoot";
import { BoardController } from "./controller";
import { mergeFeed } from "./feed";

const store = "dbs_a";
const boardId = "brd_board";
const itemId = "tsk_one";
const todo = "sts_todo";
const doing = "sts_doing";

function cursor(seq: number, id = store): Cursor {
  return `${id}.${seq}.tag`;
}

function card(version: number, patch: Partial<ItemCard> = {}): ItemCard {
  return {
    id: itemId,
    board_id: boardId,
    kind: "task",
    number: 4,
    title: "Task",
    status_id: todo,
    rank: "U",
    subscriber_count: 0,
    priority: "none",
    version,
    comment_count: 0,
    created_by: { id: "agt_h", name: "human" },
    created_at: 1,
    updated_at: 1,
    status_changed_at: 1,
    ...patch,
  };
}

function detail(version: number, description: string, patch: Partial<ItemDetail> = {}): ItemDetail {
  return { ...card(version), description, ...patch };
}

function comment(id: string, at: number, body = id): Comment {
  return { id, item_id: itemId, author: { id: "agt_b", name: "builder" }, body, kind: "comment", created_at: at };
}

function event(seq: number, kind: string, data: unknown, patch: Partial<EventEnvelope> = {}): EventEnvelope {
  return { cursor: cursor(seq), seq, at: seq, actor: "agt_b", actor_name: "builder", board: boardId, item: itemId, kind, data, ...patch };
}

function page<T>(items: T[], seq: number, next?: string): Paged<T> {
  return next === undefined ? { items, cursor: cursor(seq) } : { items, cursor: cursor(seq), next };
}

function conflict(reason: string): ApiError {
  return new ApiError({ code: "conflict", message: reason, details: { reason }, retryable: false }, 409);
}

interface Call {
  method: MethodName;
  params: Record<string, unknown>;
}

/** An RPC fake: each method answers from its handler (a value, a thrown error, or a promise). */
function fakeRpc(handlers: Partial<Record<MethodName, (params: Record<string, unknown>, call: number) => unknown>>): { rpc: Rpc; calls: Call[] } {
  const calls: Call[] = [];
  const counts = new Map<MethodName, number>();
  const rpc = (async (method: MethodName, params: unknown) => {
    const n = (counts.get(method) ?? 0) + 1;
    counts.set(method, n);
    calls.push({ method, params: params as Record<string, unknown> });
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected ${method}`);
    return handler(params as Record<string, unknown>, n);
  }) as Rpc;
  return { rpc, calls };
}

const settle = async (): Promise<void> => {
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
};

const boardInfo = {
  board: { id: boardId, slug: "web", name: "Web", instructions: "", instructions_version: 1, version: 1, created_by: { id: "agt_h", name: "human" }, created_at: 1, updated_at: 1 },
  task_statuses: [
    { id: todo, board_id: boardId, kind: "task", name: "Todo", category: "queued", position: 0 },
    { id: doing, board_id: boardId, kind: "task", name: "Doing", category: "active", position: 1 },
  ],
  project_statuses: [],
  cursor: cursor(1),
};

// ---- The store -------------------------------------------------------------

describe("task reference access and ordering", () => {
  beforeEach(() => {
    vi.stubGlobal("requestAnimationFrame", vi.fn(() => 1));
    vi.stubGlobal("cancelAnimationFrame", vi.fn());
  });
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });
  const current = "web#4";
  const alias = "old#2";
  const row = { ref: current, item: { ...card(1), board_slug: "web", status_category: "active" } };

  it("keeps the hosted link during a routine refresh", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"] });
    const { rpc } = fakeRpc({ resolve_items: (_, call) => page([row], call) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const changed = vi.fn();
    refs.watch([current], changed);
    await refs.flush();
    await vi.advanceTimersByTimeAsync(30_000);
    refs.refresh();
    await vi.advanceTimersByTimeAsync(50);
    expect(refs.get(current), "keep the link until the second answer").toBeDefined();
    await refs.flush();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(refs.get(current)).toBeDefined();
    expect(changed).toHaveBeenCalledTimes(1);
    refs.dispose();
  });

  it("keeps all visible links through a full refresh of 2000 references", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"] });
    const links = Array.from({ length: 200 }, (_, index) => `web#${index + 1}`);
    const { rpc, calls } = fakeRpc({ resolve_items: ({ refs }, call) => {
      const answer = page((refs as string[]).map((ref) => ({ ...row, ref })), call);
      return call <= 20 ? answer : new Promise((resolve) => setTimeout(() => resolve(answer), 4000));
    } });
    const refs = new TaskRefs(rpc, store, vi.fn());
    refs.watch(Array.from({ length: 1800 }, (_, index) => `one#${index + 1}`), vi.fn());
    const changed = vi.fn();
    const initial = refs.watch(links, vi.fn());
    for (let index = 0; index < 20; index++) await refs.flush();
    initial();
    refs.watch(links, changed, links);
    expect(links.every((ref) => refs.get(ref))).toBe(true);
    await vi.advanceTimersByTimeAsync(30_000);
    refs.refresh();
    for (let index = 0; index < 20; index++) {
      const read = refs.flush();
      await vi.advanceTimersByTimeAsync(4000);
      await read;
      expect(links.every((ref) => refs.get(ref)), "keep all visible links during the sweep").toBe(true);
    }
    expect(calls).toHaveLength(40);
    expect(changed).not.toHaveBeenCalled();
    refs.refresh();
    await vi.advanceTimersByTimeAsync(90_000);
    expect(links.some((ref) => refs.get(ref))).toBe(false);
    expect(changed).toHaveBeenCalledTimes(2);
    refs.dispose();
  });

  it("expires a hosted link while its refresh waits for another batch", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setTimeout", "clearTimeout"] });
    let finish!: (value: unknown) => void;
    const response = new Promise((resolve) => { finish = resolve; });
    const { rpc } = fakeRpc({ resolve_items: (_, call) => call === 3 ? response : page([row], 10 + call) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const local = new TaskRefs(rpc, store, vi.fn(), boardId);
    const changed = vi.fn();
    refs.watch([current], changed);
    local.watch([current], vi.fn());
    await refs.flush();
    await local.flush();
    await vi.advanceTimersByTimeAsync(89_999);
    expect(refs.get(current)).toBeDefined();
    const other = vi.fn();
    refs.watch([alias], other);
    const pending = refs.flush();
    refs.refresh();
    await vi.advanceTimersByTimeAsync(1);
    expect(refs.get(current), "use plain text at expiry").toBeUndefined();
    expect(changed).toHaveBeenCalledTimes(2);
    expect(other).not.toHaveBeenCalled();
    expect(local.get(current)).toBeDefined();
    finish(page([], 13));
    await pending;
    await refs.flush();
    expect(refs.get(current)).toBeDefined();
    refs.dispose();
    local.dispose();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("combines refreshes during a read into one more batch", async () => {
    const { rpc, calls } = fakeRpc({ resolve_items: (_, call) => page(call === 1 ? [row] : [], 10 + call) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    refs.watch([current], vi.fn());
    const pending = refs.flush();
    refs.refresh();
    refs.refresh();
    await refs.flush();
    expect(calls).toHaveLength(1);
    await pending;
    await refs.flush();
    await refs.flush();
    expect(calls, "repeat the active read once").toHaveLength(2);
    expect(refs.get(current)).toBeUndefined();
    refs.dispose();
  });

  it("admits a waiting reference when a cache slot opens", async () => {
    const { rpc, calls } = fakeRpc({ resolve_items: (_, call) => page([row], 10 + call) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const release = refs.watch([alias], vi.fn());
    refs.watch(Array.from({ length: 1999 }, (_, index) => `app#${index + 1}`), vi.fn());
    refs.watch([current, "web#5"], vi.fn());
    for (let batch = 0; batch < 21; batch++) await refs.flush();
    expect(calls).toHaveLength(20);
    expect(refs.get(current)).toBeUndefined();
    release();
    await settle();
    await refs.flush();
    expect(calls[20]?.params.refs, "use the free slot").toEqual([current]);
    expect(refs.get(current)).toBeDefined();
    refs.dispose();
  });

  it("keeps links when only the board name changes", async () => {
    const { rpc, calls } = fakeRpc({ resolve_items: () => page([row], 10) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const changed = vi.fn();
    refs.watch([current], changed);
    await refs.flush();
    refs.applyEvent(event(11, "board_updated", { fields: ["name"] }, { item: undefined }));
    expect(refs.get(current), "keep the link on a name change").toBeDefined();
    expect(changed).toHaveBeenCalledTimes(1);
    await refs.flush();
    expect(calls).toHaveLength(1);
    refs.applyEvent(event(12, "board_updated", { fields: ["name", "aliases"] }, { item: undefined }));
    expect(refs.get(current)).toBeUndefined();
    refs.dispose();
  });

  it("assigns the link slots to the visible project tab", async () => {
    const { rpc } = fakeRpc({ resolve_items: () => page([row], 10) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const initial = refs.watch([current], vi.fn());
    await refs.flush();
    const mount = (visible: boolean) => {
      const pass = taskRefPass(parseMarkdown(`${current} `.repeat(200)), undefined, visible);
      const links = pass.compose((ref) => refs.get(ref), undefined, refs.available);
      const close = refs.watch(pass.refs, vi.fn(), Array.from(links.values(), (chip) => chip.key), pass.limited);
      return { count: links.size, close };
    };
    const overview = mount(false);
    const activity = mount(true);
    expect(activity.count, "give the visible tab all link slots").toBe(200);
    expect(overview.count).toBe(0);
    expect(refs.available).toBe(0);
    overview.close();
    activity.close();
    expect(mount(true).count).toBe(200);
    initial();
    refs.dispose();
  });

  it("checks project tab visibility without checkVisibility", async () => {
    const { render } = await import("../views/TaskRefChips");
    let visible = false;
    class Paragraph {
      isConnected = true;
      append() {}
      getClientRects() { return visible ? [{}] : []; }
    }
    vi.stubGlobal("Element", Paragraph);
    vi.stubGlobal("HTMLAnchorElement", class {});
    vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
    vi.stubGlobal("document", { createElement: () => new Paragraph(), createTextNode: String });
    vi.mocked(requestAnimationFrame).mockImplementation((check) => { check(0); return 1; });
    const subscribe = vi.fn(() => vi.fn());
    const scope = {
      controller: { store: { card: { kind: "project" }, subscribe } },
      props: { membershipFailed: true, onReload: () => vi.fn() },
      blocked: () => true,
    } as unknown as Parameters<typeof render>[0];
    createRoot((dispose) => {
      const initial = render(scope, current, undefined, undefined);
      const hidden = render(scope, current, undefined, initial);
      expect(subscribe).not.toHaveBeenCalled();
      visible = true;
      render(scope, current, undefined, hidden);
      expect(subscribe).toHaveBeenCalledTimes(1);
      dispose();
    });
  });

  it("updates a mounted comment when the description returns link slots", async () => {
    const { rpc } = fakeRpc({ resolve_items: () => page([row], 10) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const description = refs.watch([current], vi.fn(), Array(200).fill(current));
    await refs.flush();
    const comment = vi.fn();
    const pass = taskRefPass(parseMarkdown(current));
    const chips = pass.compose((ref) => refs.get(ref), undefined, 0);
    expect(chips.size).toBe(0);
    const close = refs.watch(pass.refs, comment, pass.links, pass.limited);
    const other = vi.fn();
    refs.watch([current], other);
    description();
    await settle();
    expect(comment, "notify the comment about free slots").toHaveBeenCalledTimes(1);
    expect(other).not.toHaveBeenCalled();
    expect(refs.available).toBe(200);
    const updated = taskRefPass(parseMarkdown(current));
    expect(updated.compose((ref) => refs.get(ref), undefined, refs.available).size).toBe(1);
    close();
    refs.dispose();
  });

  it("admits the next document after more than 4000 documents wait", async () => {
    const { rpc, calls } = fakeRpc({ resolve_items: () => page([row], 10) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const release = refs.watch(["one#2000"], vi.fn());
    refs.watch(Array.from({ length: 1999 }, (_, index) => `one#${index + 1}`), vi.fn());
    for (let index = 0; index < 20; index++) await refs.flush();
    const earlier = Array.from({ length: 4001 }, (_, index) => refs.watch([`two#${index + 1}`], () => {}));
    const changed = vi.fn();
    refs.watch([current], changed);
    refs.watch([alias], vi.fn());
    earlier.forEach((close) => close());
    release();
    await settle();
    await refs.flush();
    expect(calls[20]?.params.refs, "admit the next document in order").toEqual([current]);
    expect(changed).toHaveBeenCalledTimes(1);
    refs.dispose();
  });

  it("admits a mounted reference after 4000 earlier references leave", async () => {
    const { rpc, calls } = fakeRpc({ resolve_items: () => page([row], 10) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const first = refs.watch(Array.from({ length: 2000 }, (_, index) => `one#${index + 1}`), vi.fn());
    const second = refs.watch(Array.from({ length: 2000 }, (_, index) => `two#${index + 1}`), vi.fn());
    const changed = vi.fn();
    refs.watch([current], changed);
    second();
    first();
    await settle();
    await refs.flush();
    expect(calls[0]?.params.refs, "read the last mounted reference").toEqual([current]);
    expect(refs.get(current)).toBeDefined();
    expect(changed).toHaveBeenCalledTimes(1);
    refs.dispose();
  });

  it.each(["item_updated", "item_board_changed", "item_deleted"])("rejects a first read overtaken by %s", async (kind) => {
    let release!: (value: unknown) => void;
    const held = new Promise((resolve) => { release = resolve; });
    const { rpc, calls } = fakeRpc({ resolve_items: (_, call) => call === 1 ? held : page([row], 12) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const changed = vi.fn();
    refs.watch([current, alias], changed);
    const read = refs.flush();
    refs.applyEvent(event(11, kind, { item: card(2, { title: "Do not display" }) }));
    release(page([row, { ...row, ref: alias }], 10));
    await read;
    expect(changed).not.toHaveBeenCalled();
    expect(refs.get(current)).toBeUndefined();
    await refs.flush();
    expect(calls).toHaveLength(2);
    expect(refs.get(current)?.title).toBe("Task");
    expect(refs.get(alias)).toBeUndefined();
    refs.applyEvent(event(9, "item_deleted", {}));
    expect(refs.get(current)).toBeDefined();
    refs.applyEvent(event(13, "item_board_changed", {}));
    expect(refs.get(current)).toBeUndefined();
    refs.dispose();
  });

  it("shows plain text for an alias that lost access, without reading the destination", async () => {
    const { rpc } = fakeRpc({ resolve_items: (_, call) => page(call === 1 ? [row, { ...row, ref: alias }] : [row], 10 + call) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    refs.watch([current, alias], vi.fn());
    await refs.flush();
    expect(refs.get(alias)).toBeDefined();
    refs.refresh();
    await refs.flush();
    expect(refs.get(alias)).toBeUndefined();
    expect(refs.get(current)).toBeDefined();
    refs.dispose();
  });

  it("ignores an authorization error after disposal", async () => {
    let fail!: (error: ApiError) => void;
    const response = new Promise<never>((_, reject) => { fail = reject; });
    const { rpc } = fakeRpc({ resolve_items: (_, call) => call === 1 ? page([row], 10) : response });
    const onUnauthorized = vi.fn();
    const refs = new TaskRefs(rpc, store, onUnauthorized);
    refs.watch([current], vi.fn());
    await refs.flush();
    expect(refs.get(current)).toBeDefined();
    refs.refresh();
    const pending = refs.flush();
    refs.dispose();
    fail(new ApiError({ code: "unauthorized", message: "Sign in", retryable: false }, 401));
    await pending;
    expect(onUnauthorized).not.toHaveBeenCalled();
    expect(refs.get(current)).toBeUndefined();
  });

  it.each([
    { status: 401, code: "unknown" },
    { status: 403, code: "forbidden" },
    { status: 404, code: "not_found" },
  ] as const)("shows the original text on access loss ($status)", async ({ status, code }) => {
    const { rpc } = fakeRpc({ resolve_items: (_, call) => {
      if (call === 1) return page([row], 10);
      throw new ApiError({ code, message: "No access", retryable: false }, status);
    } });
    const refs = new TaskRefs(rpc, store, vi.fn());
    const changed = vi.fn();
    refs.watch([current], changed);
    await refs.flush();
    expect(refs.get(current)).toBeDefined();
    changed.mockClear();
    refs.watch(["web#5"], vi.fn());
    await refs.flush();
    expect(refs.get(current), "remove the previous link").toBeUndefined();
    expect(changed).toHaveBeenCalledTimes(1);
    const blocks = parseMarkdown(`See ${current}`);
    expect(taskRefPass(blocks).compose((ref) => refs.get(ref)).size).toBe(0);
    const paragraph = blocks[0];
    expect(paragraph?.t === "p" && inlineText(paragraph.c)).toBe(`See ${current}`);
    refs.dispose();
  });

  it("ends a pending batch at the deadline and accepts the next refresh", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    let finish!: (value: unknown) => void;
    const response = new Promise((resolve) => { finish = resolve; });
    const { rpc } = fakeRpc({ resolve_items: (_, call) => call === 2 ? response : page([row], 10 + call) });
    const refs = new TaskRefs(rpc, store, vi.fn());
    refs.watch([current], vi.fn());
    await refs.flush();
    expect(refs.get(current)).toBeDefined();
    refs.refresh();
    const pending = refs.flush();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(refs.get(current), "remove the link at the deadline").toBeUndefined();
    await pending;
    refs.refresh();
    await refs.flush();
    expect(refs.get(current)).toBeDefined();
    finish(page([], 12));
    await settle();
    expect(refs.get(current)).toBeDefined();
    refs.dispose();
  });
});

describe("ItemStore: versions and seqs", () => {
  it("applies a card only when its version is newer", () => {
    const s = new ItemStore();
    s.applyDetail(detail(3, "text"), cursor(10));
    s.applyEvent(event(11, "item_moved", { item: card(2, { status_id: doing }), from_status: todo }));
    expect(s.card?.status_id).toBe(todo);
    s.applyEvent(event(12, "item_moved", { item: card(4, { status_id: doing }), from_status: todo }));
    expect(s.card?.status_id).toBe(doing);
    expect(s.card?.version).toBe(4);
    // A late read of an older version changes nothing.
    s.applyDetail(detail(3, "old text"), cursor(9));
    expect(s.card?.version).toBe(4);
    expect(s.description).toBe("text");

    // Subscription levels (the card lists only ids) follow the same version rule.
    const levels = new ItemStore();
    const agent = { id: "agt_a", name: "a" };
    const level = (version: number, from: string | null, to: string | null) =>
      event(20 + version, "item_updated", { item: card(version), fields: ["subscribers"], changes: [{ field: "subscription_level", agent, from, to }] });
    levels.applyDetail(detail(3, "text", { subscribers: [{ agent, level: "status" }] }), cursor(10));
    levels.applyEvent(level(4, "status", "all"));
    expect(levels.level("agt_a")).toBe("all");
    // An older read or event, and a write answered as of an older version, change nothing.
    levels.applyDetail(detail(3, "text", { subscribers: [{ agent, level: "status" }] }), cursor(9));
    levels.applyEvent(level(2, "all", "none"));
    levels.applyWrittenLevel("agt_a", "none", 4);
    expect(levels.level("agt_a")).toBe("all");
    // A newer write answer shows; a newer read replaces the levels; a removal forgets one.
    levels.applyWrittenLevel("agt_a", "none", 5);
    expect(levels.level("agt_a")).toBe("none");
    levels.applyDetail(detail(6, "text", { subscribers: [{ agent, level: "status" }] }), cursor(12));
    expect(levels.level("agt_a")).toBe("status");
    levels.applyEvent(level(7, "status", null));
    expect(levels.level("agt_a")).toBeUndefined();
    // A newer subscribers_changed adding an agent whose level is not held (a
    // comment mention's auto-subscription carries no level change) re-reads.
    const added = (version: number) => event(40 + version, "subscribers_changed", { item: card(version), added: [agent], removed: [] });
    expect(levels.applyEvent(added(8)).repull).toBe(true);
    levels.applyDetail(detail(8, "text", { subscribers: [{ agent, level: "status" }] }), cursor(50));
    expect(levels.level("agt_a")).toBe("status");
    // With the level held, or for an older card, it does not.
    expect(levels.applyEvent(added(9)).repull).toBe(false);
    expect(levels.applyEvent(added(7)).repull).toBe(false);
  });

  it("takes a status_category-only item_updated at an equal version, and nothing else from it", () => {
    const s = new ItemStore();
    s.applyDetail(detail(3, "text", { status_category: "active", fields: { brief: "a" } }), cursor(10));
    // A reclassified status: no version bump, only the projection changes.
    s.applyEvent(event(11, "item_updated", { item: card(3, { status_category: "review", title: "stale" }), fields: ["status_category"] }));
    expect(s.card).toMatchObject({ version: 3, status_category: "review", title: "Task", fields: { brief: "a" } });
    // Any other equal-version update is still ignored, and an older one too.
    s.applyEvent(event(12, "item_updated", { item: card(3, { status_category: "done", title: "stale" }), fields: ["title"] }));
    s.applyEvent(event(13, "item_updated", { item: card(2, { status_category: "done" }), fields: ["status_category"] }));
    expect(s.card).toMatchObject({ version: 3, status_category: "review", title: "Task" });
    // A newer card replaces it whole, its fields included.
    s.applyEvent(event(14, "item_updated", { item: card(4, { status_category: "review", fields: { brief: "b" } }), fields: ["fields"] }));
    expect(s.card).toMatchObject({ version: 4, fields: { brief: "b" } });
  });

  it("marks the text stale when an event names the description, and adopts only newer text", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, "one"), cursor(5));
    const moved = s.applyEvent(event(6, "item_moved", { item: card(2), from_status: todo }));
    expect(moved.repull).toBe(false);
    const updated = s.applyEvent(event(7, "item_updated", { item: card(3), fields: ["description"] }));
    expect(updated.repull).toBe(true);
    expect(s.textStale).toBe(true);
    expect(s.card?.version).toBe(3);
    // A re-pull that raced and returns version 2 does not satisfy it.
    s.applyDetail(detail(2, "one"), cursor(6));
    expect(s.textStale).toBe(true);
    s.applyDetail(detail(3, "three"), cursor(7));
    expect(s.textStale).toBe(false);
    expect(s.description).toBe("three");
    expect(s.descriptionVersion).toBe(3);
    // The dependency list is detail-only too: a dependency done (only the
    // counters change) marks it stale, and a read no older than the last
    // adopted one (by its cursor's seq) replaces it.
    const dep = (done: boolean, title = "Dep") => ({ id: "tsk_2", number: 2, title, status_id: done ? doing : todo, done });
    s.applyDetail(detail(4, "three", { dependencies: [dep(false)], dep_count: 1, open_deps: 1 }), cursor(8));
    expect(s.card).not.toHaveProperty("dependencies");
    expect(s.applyEvent(event(9, "item_updated", { item: card(5, { dep_count: 1, open_deps: 0 }), fields: ["open_deps"], changes: [] })).repull).toBe(true);
    s.applyDetail(detail(4, "three", { dependencies: [dep(false)] }), cursor(9));
    expect(s.dependencies.map((d) => d.done)).toEqual([false]);
    s.applyDetail(detail(5, "three", { dependencies: [dep(true)], dep_count: 1, open_deps: 0 }), cursor(10));
    expect(s.textStale).toBe(false);
    expect(s.dependencies.map((d) => d.done)).toEqual([true]);
    // A dependency renamed: the dependent's version stays, a later read at
    // the same version adopts the fresher rows (its own fields untouched).
    s.applyDetail(detail(5, "three", { dependencies: [dep(true, "Dep renamed")], dep_count: 1, open_deps: 0 }), cursor(12));
    expect(s.dependencies.map((d) => d.title)).toEqual(["Dep renamed"]);
    expect(s.descriptionVersion).toBe(5);
    // A read from before that one, answering late, never overwrites the newer rows.
    s.applyDetail(detail(5, "three", { dependencies: [dep(true)], dep_count: 1, open_deps: 0 }), cursor(11));
    expect(s.dependencies.map((d) => d.title)).toEqual(["Dep renamed"]);
    // Cross-board dependencies: a task on another board starting to depend
    // on this one is this item's own `dependents` change (version +1, on
    // this board's stream): it re-pulls, and the dependents (the "Blocks"
    // rows) follow the dependency rows' rule, so an older read never
    // replaces them.
    const dependent = { id: "tsk_7", number: 7, title: "Ship", status_id: "sts_other", done: false, board: { id: "brd_ops", slug: "ops" } };
    expect(s.applyEvent(event(13, "item_updated", { item: card(6), fields: ["dependents"], changes: [{ field: "dependents", added: [dependent] }] })).repull).toBe(true);
    s.applyDetail(detail(6, "three", { dependents: [dependent] }), cursor(14));
    expect(s.dependents.map((d) => `${d.board?.slug ?? ""}#${d.number}`)).toEqual(["ops#7"]);
    s.applyDetail(detail(5, "three"), cursor(13));
    expect(s.dependents).toHaveLength(1);
  });

  it("holds title and description mentions with the texts they were read for, and re-pulls for newer ones", () => {
    const bob = { id: "agt_bob", name: "bob" };
    const s = new ItemStore();
    s.applyDetail(detail(1, "ask @bob", { title: "Fix @bob", mentions: [
      { source: { kind: "title" }, agent: bob, start: 4, len: 4 },
      { source: { kind: "description" }, agent: bob, start: 4, len: 4 },
    ] }), cursor(5));
    expect(s.titleMentions.map((m) => m.start)).toEqual([4]);
    expect(s.descriptionMentions.map((m) => m.start)).toEqual([4]);
    // A rename to a title with an @ wants that title's mentions: a re-pull; the old ones no longer apply.
    const renamed = s.applyEvent(event(6, "item_updated", { item: card(2, { title: "Now @bob fixes" }), fields: ["title"] }));
    expect(renamed.repull).toBe(true);
    expect(s.mentionsStale).toBe(true);
    expect(s.titleMentions).toEqual([]);
    expect(s.descriptionMentions).toHaveLength(1);
    // A re-pull that raced (older version) neither satisfies it nor replaces the held ones.
    s.applyDetail(detail(1, "ask @bob", { title: "Fix @bob" }), cursor(6));
    expect(s.mentionsStale).toBe(true);
    s.applyDetail(detail(2, "ask @bob", { title: "Now @bob fixes", mentions: [
      { source: { kind: "title" }, agent: bob, start: 4, len: 4 },
      { source: { kind: "description" }, agent: bob, start: 4, len: 4 },
    ] }), cursor(7));
    expect(s.mentionsStale).toBe(false);
    expect(s.titleMentions.map((m) => m.start)).toEqual([4]);
    // A rename without an @ wants nothing; the held mentions stop applying to the new title.
    expect(s.applyEvent(event(8, "item_updated", { item: card(3, { title: "Plain" }), fields: ["title"] })).repull).toBe(false);
    expect(s.titleMentions).toEqual([]);
    // A recorded mention change wants newer ones too (a description edit already re-pulls).
    expect(s.applyEvent(event(9, "item_updated", { item: card(4, { title: "Plain" }), fields: ["title"], changes: [
      { field: "mentions", source: { kind: "title" }, removed: [bob] },
    ] })).repull).toBe(true);
    // The viewer's own save: its answer has no occurrences; the re-read after it brings them.
    s.applyWritten(card(5, { title: "Again @bob" }), { description: "ask @bob", links: [], base: 2 });
    s.wantMentions(5);
    s.applyDetail(detail(5, "ask @bob", { title: "Again @bob", mentions: [{ source: { kind: "title" }, agent: bob, start: 6, len: 4 }] }), cursor(10));
    expect(s.mentionsStale).toBe(false);
    expect(s.titleMentions.map((m) => m.start)).toEqual([6]);
    expect(s.descriptionMentions).toEqual([]);
  });

  it("applies the comment count by seq, never by version", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, "", { comment_count: 2 }), cursor(10));
    expect(s.commentCount).toBe(2);
    s.applyEvent(event(9, "comment_added", { comment: comment("cmt_old", 1), comment_count: 1 }));
    expect(s.commentCount).toBe(2);
    s.applyEvent(event(12, "comment_added", { comment: comment("cmt_new", 5), comment_count: 3 }));
    expect(s.commentCount).toBe(3);
    s.applyEvent(event(11, "item_counters", { item_id: itemId, comment_count: 9 }));
    expect(s.commentCount).toBe(3);
  });

  it("applies the sub-task counters by seq: a newer event wins, an older one or read never undoes it", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, "", { child_count: 0, open_child_count: 0 }), cursor(10));
    expect(s.subTaskCounts).toEqual({ total: 0, open: 0 });
    // An event held while the first read ran is replayed after it: newer than the read, it wins.
    s.applyEvent(event(12, "item_counters", { item_id: itemId, comment_count: 0, child_count: 2, open_child_count: 1 }));
    expect(s.subTaskCounts).toEqual({ total: 2, open: 1 });
    s.applyEvent(event(11, "item_counters", { item_id: itemId, comment_count: 0, child_count: 9, open_child_count: 9 }));
    s.applyDetail(detail(1, "", { child_count: 0, open_child_count: 0 }), cursor(11));
    expect(s.subTaskCounts).toEqual({ total: 2, open: 1 });
    // Without the feature the open count is absent, never 0.
    s.applyEvent(event(13, "item_counters", { item_id: itemId, comment_count: 0, child_count: 3 }));
    expect(s.subTaskCounts).toEqual({ total: 3, open: undefined });
    // A reload (after a stream reset) is the new timeline: its counters stand.
    s.adoptReload(detail(2, "", { child_count: 4, open_child_count: 2 }), cursor(5));
    expect(s.subTaskCounts).toEqual({ total: 4, open: 2 });
  });

  it("applies the attachment count by seq and never restores a removed attachment from an older read", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, "", { attachment_count: 1 }), cursor(10));
    const file = { id: "att_1", board_id: boardId, item_id: itemId, comment_id: "cmt_a", name: "a.png", size: 3, content_type: "image/png", sha256: "0".repeat(64), uploader: { id: "agt_b", name: "builder" }, created_at: 2 };
    s.applyEvent(event(9, "attachment_added", { item: card(1, { attachment_count: 0 }), attachment: file }));
    expect(s.attachmentCount).toBe(1);
    s.applyEvent(event(11, "attachment_removed", { item: card(1, { attachment_count: 0 }), attachment: file }));
    expect(s.attachmentCount).toBe(0);
    expect(s.attachments.has("att_1")).toBe(false);
    // A list page or comment read from before the removal still carries it.
    s.applyAttachmentsPage(page([file], 10));
    s.applyCommentsPage(page([{ ...comment("cmt_a", 1), attachments: [file] }], 10));
    expect(s.attachments.has("att_1")).toBe(false);
    expect(s.attachments.forComment("cmt_a")).toEqual([]);
  });

  it("ignores events of other items and other stores", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    s.applyEvent(event(2, "item_moved", { item: { ...card(5), id: "tsk_other" }, from_status: todo }, { item: "tsk_other" }));
    s.applyEvent({ ...event(3, "item_moved", { item: card(6), from_status: todo }), cursor: cursor(3, "dbs_other") });
    expect(s.card?.version).toBe(1);
  });

  it("treats item_deleted as final", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, "x"), cursor(1));
    const effect = s.applyEvent(event(2, "item_deleted", { item_id: itemId, kind: "task", status_id: todo, version: 1 }, { item: undefined }));
    expect(effect.deleted).toBe(true);
    expect(s.deleted).toBe(true);
    s.applyEvent(event(3, "item_updated", { item: card(9), fields: ["title"] }));
    s.applyDetail(detail(9, "back"), cursor(9));
    expect(s.card?.version).toBe(1);
    expect(s.description).toBe("x");
  });
});

describe("ItemStore: comment paging", () => {
  it("holds live comments before the first page, shows live ones at once after it, and prepends older pages", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    // Arrives before the first page lands: held, not shown yet.
    s.applyEvent(event(11, "comment_added", { comment: comment("cmt_d", 4), comment_count: 4 }));
    expect(s.comments.items).toEqual([]);
    // First page arrives newest first with older pages remaining: held live comment merges once.
    s.applyCommentsPage(page([comment("cmt_c", 3), comment("cmt_b", 2)], 10, "p2"));
    expect(s.comments.loaded).toBe(true);
    expect(s.comments.complete).toBe(false);
    expect(s.comments.items.map((c) => c.id)).toEqual(["cmt_b", "cmt_c", "cmt_d"]);
    // Once the first page is in, live comments show at once even while older pages remain.
    s.applyEvent(event(12, "comment_added", { comment: comment("cmt_e", 6), comment_count: 5 }));
    s.applyOwnComment(comment("cmt_0", 5), 6, cursor(13));
    expect(s.comments.items.map((c) => c.id)).toEqual(["cmt_b", "cmt_c", "cmt_d", "cmt_0", "cmt_e"]);
    // Older page inserts before the shown items and completes the list when `next` is absent.
    s.applyCommentsPage(page([comment("cmt_b", 2), comment("cmt_a", 1)], 10));
    expect(s.comments.complete).toBe(true);
    expect(s.comments.items.map((c) => c.id)).toEqual(["cmt_a", "cmt_b", "cmt_c", "cmt_d", "cmt_0", "cmt_e"]);
    // A replayed event and a duplicate page change nothing.
    s.applyEvent(event(11, "comment_added", { comment: comment("cmt_d", 4), comment_count: 6 }));
    s.applyCommentsPage(page([comment("cmt_b", 2), comment("cmt_a", 1)], 12));
    expect(s.comments.items.map((c) => c.id)).toEqual(["cmt_a", "cmt_b", "cmt_c", "cmt_d", "cmt_0", "cmt_e"]);
  });

  it("orders history by seq and deduplicates it", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    const created = event(1, "item_created", { item: card(1) });
    const moved = event(5, "item_moved", { item: card(2, { status_id: doing }), from_status: todo, message: "why" });
    s.applyEvent(moved);
    s.applyHistoryPage(page([created, moved], 5));
    s.applyEvent(moved);
    s.applyEvent(event(7, "comment_added", { comment: comment("cmt_x", 7), comment_count: 1 }));
    s.applyEvent(event(8, "item_counters", { item_id: itemId, comment_count: 1 }));
    expect(s.history.items.map((e) => e.seq)).toEqual([1, 5, 7]);
  });
});

// ---- Comment threads ---------------------------------

describe("ItemStore: comment threads", () => {
  const human = { id: "agt_h", name: "human" };
  const reply = (id: string, at: number, root: string): Comment => ({ ...comment(id, at), reply_to: root });
  const resolved = (root: Comment, at: number, answer?: string): Comment => ({ ...root, resolved_at: at, resolved_by: human, ...(answer === undefined ? {} : { resolved_by_comment: answer }) });
  const ids = (list: readonly Comment[]): string[] => list.map((c) => c.id);

  it("holds replies under their root from every source, once each, in creation order", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    const root = comment("cmt_r", 1);
    s.applyHistoryPage(page([event(2, "comment_added", { comment: root, comment_count: 1 }), event(3, "comment_added", { comment: reply("cmt_a", 3, "cmt_r"), comment_count: 2, reply_to: "cmt_r" })], 3, "h2"));
    // A live reply naming its root only on the event; a comment page; the thread's own page; the own answer.
    s.applyEvent(event(9, "comment_added", { comment: comment("cmt_d", 9), comment_count: 5, reply_to: "cmt_r" }));
    s.applyCommentsPage(page([root, reply("cmt_a", 3, "cmt_r"), reply("cmt_b", 4, "cmt_r")], 8, "c2"));
    s.applyThreadPage("cmt_r", page([reply("cmt_a", 3, "cmt_r"), reply("cmt_b", 4, "cmt_r"), reply("cmt_c", 5, "cmt_r")], 8));
    s.applyOwnComment(reply("cmt_e", 10, "cmt_r"), 6, cursor(10));
    s.applyEvent(event(10, "comment_added", { comment: reply("cmt_e", 10, "cmt_r"), comment_count: 6, reply_to: "cmt_r" }));
    expect(ids(s.threads.repliesOf("cmt_r"))).toEqual(["cmt_a", "cmt_b", "cmt_c", "cmt_d", "cmt_e"]);
    // The history and the comment list still page; the thread read every reply.
    expect(s.history.complete).toBe(false);
    expect(s.threadComplete("cmt_r")).toBe(true);
    expect(s.threadComplete("cmt_other")).toBe(false);
    // The thread reader's comment pages (for the threads only): replies join, the feed's list does not
    // change, and the last page holds every root's replies.
    const listed = s.comments.items.map((c) => c.id);
    s.applyReplyPage(page([reply("cmt_f", 11, "cmt_r")], 12, "r2"));
    expect(s.threadComplete("cmt_other")).toBe(false);
    s.applyReplyPage(page([reply("cmt_g", 12, "cmt_other")], 12));
    expect(ids(s.threads.repliesOf("cmt_r"))).toEqual(["cmt_a", "cmt_b", "cmt_c", "cmt_d", "cmt_e", "cmt_f"]);
    expect(ids(s.threads.repliesOf("cmt_other"))).toEqual(["cmt_g"]);
    expect(s.comments.items.map((c) => c.id)).toEqual(listed);
    expect(s.threadComplete("cmt_other")).toBe(true);
  });

  it("keeps a reply that arrives before its root out of the roots until the root arrives", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    s.applyHistoryPage(page([], 1));
    s.applyCommentsPage(page([], 1));
    // Event order across a reconnect: the reply first.
    s.applyEvent(event(6, "comment_added", { comment: reply("cmt_a", 6, "cmt_r"), comment_count: 2, reply_to: "cmt_r" }));
    expect(ids(s.threads.repliesOf("cmt_r"))).toEqual(["cmt_a"]);
    // Not a root of the feed's: `replyRoot` names its thread, so the panel never lists it as one.
    expect(s.comments.items.find((c) => c.id === "cmt_a")?.reply_to).toBe("cmt_r");
    s.applyEvent(event(5, "comment_added", { comment: comment("cmt_r", 5), comment_count: 2 }));
    expect(ids(s.threads.repliesOf("cmt_r"))).toEqual(["cmt_a"]);
    expect(s.threads.resolution("cmt_r")).toBeNull();
  });

  it("orders a root's resolution by seq, from events, history and pages, never by arrival", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    const root = comment("cmt_r", 1);
    // A page read at seq 20 holds the thread resolved with an answer.
    s.applyCommentsPage(page([resolved(root, 15, "cmt_a"), reply("cmt_a", 2, "cmt_r")], 20));
    expect(s.threads.resolution("cmt_r")).toEqual({ at: 15, by: human, answer: "cmt_a" });
    // The history (older events) arrives after it: neither the root as written (open) nor an older resolve wins.
    s.applyHistoryPage(page([event(3, "comment_added", { comment: root, comment_count: 1 }), event(12, "thread_resolved", { root: resolved(root, 12, "cmt_x") })], 20));
    expect(s.threads.resolution("cmt_r")?.answer).toBe("cmt_a");
    // A newer reopen applies; a page read before it, answered after, changes nothing.
    s.applyEvent(event(21, "thread_reopened", { root }));
    expect(s.threads.resolution("cmt_r")).toBeNull();
    s.applyCommentsPage(page([resolved(root, 15, "cmt_a")], 20));
    expect(s.threads.resolution("cmt_r")).toBeNull();
    // A replayed resolve (equal seq) and an older one change nothing; a newer one applies.
    s.applyEvent(event(21, "thread_resolved", { root: resolved(root, 21) }));
    s.applyEvent(event(19, "thread_resolved", { root: resolved(root, 19) }));
    expect(s.threads.resolution("cmt_r")).toBeNull();
    s.applyEvent(event(22, "thread_resolved", { root: resolved(root, 22) }));
    expect(s.threads.resolution("cmt_r")).toEqual({ at: 22, by: human, answer: undefined });
    // A live comment_added of the root as written (open) never reopens it.
    s.applyEvent(event(4, "comment_added", { comment: root, comment_count: 1 }));
    expect(s.threads.resolution("cmt_r")?.at).toBe(22);
    // The two thread events are history, but not feed rows of their own.
    expect(s.history.items.some((e) => e.kind === "thread_resolved")).toBe(true);
    expect(mergeFeed(s.history.items, s.comments.items, "complete").some((entry) => entry.type === "event" && entry.event.kind.startsWith("thread_"))).toBe(false);
  });

  it("forgets threads with the old timeline on a reload", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    s.applyEvent(event(5, "thread_resolved", { root: resolved(comment("cmt_r", 1), 5) }));
    s.applyEvent(event(6, "comment_added", { comment: reply("cmt_a", 6, "cmt_r"), comment_count: 2, reply_to: "cmt_r" }));
    s.adoptReload(detail(1, ""), cursor(3));
    expect(s.threads.resolution("cmt_r")).toBeNull();
    expect(s.threads.repliesOf("cmt_r")).toEqual([]);
    // The new timeline may reuse seqs: an event at seq 4 applies.
    s.applyEvent(event(4, "thread_resolved", { root: resolved(comment("cmt_r", 1), 4) }));
    expect(s.threads.resolution("cmt_r")?.at).toBe(4);
  });
});

describe("ItemController: replies and resolutions", () => {
  const human = { id: "agt_h", name: "human" };
  const loaded = async (handlers: Parameters<typeof fakeRpc>[0]) => {
    const fake = fakeRpc({ get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }), get_board: () => boardInfo, list_comments: () => page([comment("cmt_r", 1)], 5), item_history: () => page([], 5), ...handlers });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    return { c, fake };
  };
  const shown = (c: ItemController): string[] => [...c.store.threads.repliesOf("cmt_r").map((r) => r.id), ...c.store.threads.pendingOf("cmt_r").map((p) => p.key.startsWith("pending:") ? `pending:${p.body}` : p.key)];

  const mine = (id: string, at: number, body: string): Comment => ({ ...comment(id, at, body), author: human, reply_to: "cmt_r" });

  it("shows a reply at once, then the answer by id, with no duplicate whether its event comes first or last", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const written = (body: string) => ({ comment: mine("cmt_mine", 9, body), comment_count: 2, cursor: cursor(9), replayed: false });
    const { c, fake } = await loaded({ add_comment: () => new Promise((resolve) => (answer = resolve)) });
    const sending = c.addReply("cmt_r", "on it", human, "key-1");
    await settle();
    expect(fake.calls.find((x) => x.method === "add_comment")?.params).toEqual({ item: itemId, body: "on it", kind: "comment", reply_to: "cmt_r" });
    expect(shown(c)).toEqual(["pending:on it"]);
    // Its event arrives before the answer: only the reply shows, at once (no "Sending…" row beside it).
    c.applyEvent(event(9, "comment_added", { comment: mine("cmt_mine", 9, "on it"), comment_count: 2, reply_to: "cmt_r" }));
    expect(shown(c)).toEqual(["cmt_mine"]);
    const held = c.store.threads.repliesOf("cmt_r");
    // The answer then reconciles with no change.
    answer(written("on it"));
    expect((await sending).id).toBe("cmt_mine");
    expect(shown(c)).toEqual(["cmt_mine"]);
    expect(c.store.threads.repliesOf("cmt_r")).toBe(held);
    expect(c.store.threads.posted("pending:1")).toBeUndefined();
    // The event again (a replay) changes nothing.
    c.applyEvent(event(9, "comment_added", { comment: mine("cmt_mine", 9, "on it"), comment_count: 2, reply_to: "cmt_r" }));
    expect(shown(c)).toEqual(["cmt_mine"]);

    // The answer first, then the event.
    const second = await loaded({ add_comment: () => ({ ...written("again"), comment: { ...comment("cmt_two", 10, "again"), reply_to: "cmt_r" }, cursor: cursor(10) }) });
    await second.c.addReply("cmt_r", "again", human, "key-2");
    second.c.applyEvent(event(10, "comment_added", { comment: { ...comment("cmt_two", 10, "again"), reply_to: "cmt_r" }, comment_count: 2, reply_to: "cmt_r" }));
    expect(shown(second.c)).toEqual(["cmt_two"]);
  });

  it("takes a reply as posted when its own event came before a lost answer; no other reply takes its place", async () => {
    let lose: (error: unknown) => void = () => undefined;
    const { c } = await loaded({ add_comment: () => new Promise((_resolve, reject) => (lose = reject)) });
    const sending = c.addReply("cmt_r", "same", human, "key-7");
    await settle();
    // An older reply of the same text (a replay at a seq the panel held at the send), another agent's
    // reply of the same text and the signed-in agent's reply in another thread: the pending one stays.
    c.applyEvent(event(4, "comment_added", { comment: mine("cmt_old", 4, "same"), comment_count: 2, reply_to: "cmt_r" }));
    c.applyEvent(event(7, "comment_added", { comment: { ...comment("cmt_theirs", 7, "same"), reply_to: "cmt_r" }, comment_count: 3, reply_to: "cmt_r" }));
    c.applyEvent(event(8, "comment_added", { comment: { ...mine("cmt_elsewhere", 8, "same"), reply_to: "cmt_x" }, comment_count: 4, reply_to: "cmt_x" }));
    expect(shown(c)).toEqual(["cmt_old", "cmt_theirs", "pending:same"]);
    // Its own event: the reply takes the pending one's place.
    c.applyEvent(event(9, "comment_added", { comment: mine("cmt_mine", 9, "same"), comment_count: 5, reply_to: "cmt_r" }));
    expect(shown(c)).toEqual(["cmt_old", "cmt_theirs", "cmt_mine"]);
    // The answer is lost: the reply is posted, so the write resolves with it (no draft comes back).
    lose(new ApiError({ code: "unavailable", message: "connection lost", retryable: true }, 503));
    expect((await sending).id).toBe("cmt_mine");
    expect(shown(c)).toEqual(["cmt_old", "cmt_theirs", "cmt_mine"]);

    // Without its event first, a lost answer is a refusal: the pending reply goes, the error reaches the caller.
    const again = c.addReply("cmt_r", "same", human, "key-8");
    await settle();
    expect(shown(c)).toEqual(["cmt_old", "cmt_theirs", "cmt_mine", "pending:same"]);
    lose(new ApiError({ code: "unavailable", message: "connection lost", retryable: true }, 503));
    await expect(again).rejects.toThrow("connection lost");
    expect(shown(c)).toEqual(["cmt_old", "cmt_theirs", "cmt_mine"]);
  });

  it("takes a reply that a comment page brought first as posted when its own event arrives", async () => {
    const answers: Array<{ resolve: (value: unknown) => void; reject: (error: unknown) => void }> = [];
    const answer = (n: number) => answers[n] ?? { resolve: () => expect.unreachable(), reject: () => expect.unreachable() };
    const { c } = await loaded({ add_comment: () => new Promise((resolve, reject) => answers.push({ resolve, reject })) });
    const sending = c.addReply("cmt_r", "paged", human, "key-9");
    await settle();
    // The thread reader's comment page holds the reply before its event: the pending row still waits.
    c.store.applyReplyPage(page([mine("cmt_mine", 9, "paged")], 9, "more"));
    expect(shown(c)).toEqual(["cmt_mine", "pending:paged"]);
    // Its own event: the reply was held already, and the event still takes the pending one's place.
    let notified = 0;
    const stop = c.store.subscribe(() => (notified += 1));
    c.applyEvent(event(9, "comment_added", { comment: mine("cmt_mine", 9, "paged"), comment_count: 2, reply_to: "cmt_r" }));
    stop();
    expect(shown(c)).toEqual(["cmt_mine"]);
    expect(notified).toBeGreaterThan(0);
    // A lost answer then resolves with the posted reply: no draft comes back.
    answer(0).reject(new ApiError({ code: "unavailable", message: "connection lost", retryable: true }, 503));
    expect((await sending).id).toBe("cmt_mine");

    // Two replies of the same text in flight: an event matches one of them only, and a replay of
    // that event (after its answer settled it) never takes the other's place.
    const one = c.addReply("cmt_r", "twice", human, "key-10");
    const two = c.addReply("cmt_r", "twice", human, "key-11");
    await settle();
    c.applyEvent(event(10, "comment_added", { comment: mine("cmt_t1", 10, "twice"), comment_count: 3, reply_to: "cmt_r" }));
    expect(shown(c)).toEqual(["cmt_mine", "cmt_t1", "pending:twice"]);
    answer(1).resolve({ comment: mine("cmt_t1", 10, "twice"), comment_count: 3, cursor: cursor(10), replayed: false });
    expect((await one).id).toBe("cmt_t1");
    c.applyEvent(event(10, "comment_added", { comment: mine("cmt_t1", 10, "twice"), comment_count: 3, reply_to: "cmt_r" }));
    expect(shown(c)).toEqual(["cmt_mine", "cmt_t1", "pending:twice"]);
    answer(2).reject(new ApiError({ code: "unavailable", message: "connection lost", retryable: true }, 503));
    await expect(two).rejects.toThrow("connection lost");
    expect(shown(c)).toEqual(["cmt_mine", "cmt_t1"]);
  });

  it("never takes an older reply that a page brought as a later send's own: the page's cursor moves the watermark", async () => {
    let lose: (error: unknown) => void = () => undefined;
    const { c } = await loaded({ add_comment: () => new Promise((_resolve, reject) => (lose = reject)) });
    // A list_thread page read at seq 9 holds an older reply of the same text (its event, seq 8, not held yet).
    c.store.applyThreadPage("cmt_r", page([mine("cmt_old", 8, "same")], 9, "t2"));
    const sending = c.addReply("cmt_r", "same", human, "key-12");
    await settle();
    expect(shown(c)).toEqual(["cmt_old", "pending:same"]);
    // That reply's event arrives late (a history page, a slow stream): it is not this send's own.
    c.store.applyHistoryPage(page([event(8, "comment_added", { comment: mine("cmt_old", 8, "same"), comment_count: 2, reply_to: "cmt_r" })], 9, "h2"));
    expect(shown(c)).toEqual(["cmt_old", "pending:same"]);
    // The write fails: a refusal, so the draft comes back, and no file attaches to the older reply.
    lose(new ApiError({ code: "unavailable", message: "connection lost", retryable: true }, 503));
    await expect(sending).rejects.toThrow("connection lost");
    expect(shown(c)).toEqual(["cmt_old"]);

    // The same for an older reply that the thread reader's comment page brought.
    c.store.applyReplyPage(page([mine("cmt_older", 10, "again")], 11, "r2"));
    const again = c.addReply("cmt_r", "again", human, "key-13");
    await settle();
    c.applyEvent(event(10, "comment_added", { comment: mine("cmt_older", 10, "again"), comment_count: 3, reply_to: "cmt_r" }));
    lose(new ApiError({ code: "unavailable", message: "connection lost", retryable: true }, 503));
    await expect(again).rejects.toThrow("connection lost");
    expect(shown(c)).toEqual(["cmt_old", "cmt_older"]);
  });

  it("removes a refused reply, so no ghost stays, and rejects with the daemon's error", async () => {
    const { c } = await loaded({ add_comment: () => Promise.reject(new ApiError({ code: "invalid_request", message: "reply_to must name a root comment; root is cmt_r", retryable: false }, 400)) });
    await expect(c.addReply("cmt_r", "lost?", human, "key-3")).rejects.toThrow("root is cmt_r");
    expect(shown(c)).toEqual([]);
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_r"]);
  });

  it("drops a reply answered after a reload: the new timeline's events say what exists", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const { c } = await loaded({ add_comment: () => new Promise((resolve) => (answer = resolve)) });
    const sending = c.addReply("cmt_r", "late", human, "key-4");
    await settle();
    await c.load();
    await settle();
    answer({ comment: { ...comment("cmt_late", 9, "late"), reply_to: "cmt_r" }, comment_count: 2, cursor: cursor(9), replayed: false });
    await sending;
    expect(shown(c)).toEqual([]);
  });

  it("resolves and reopens with the daemon's events, not optimistically, and reads missing replies with list_thread", async () => {
    const { c, fake } = await loaded({
      resolve_thread: () => ({ cursor: cursor(7), replayed: false }),
      reopen_thread: () => ({ cursor: cursor(8), replayed: false }),
      list_thread: (params) => (params.after === undefined ? page([{ ...comment("cmt_a", 2), reply_to: "cmt_r" }], 6, "t2") : page([{ ...comment("cmt_b", 3), reply_to: "cmt_r" }], 6)),
    });
    await c.resolveThread("cmt_r", "cmt_a", "key-5");
    expect(fake.calls.find((x) => x.method === "resolve_thread")?.params).toEqual({ root: "cmt_r", answer: "cmt_a" });
    // The answer is not the thread's state: a refusal elsewhere (already resolved) would make it wrong.
    expect(c.store.threads.resolution("cmt_r")).toBeNull();
    c.applyEvent(event(7, "thread_resolved", { root: { ...comment("cmt_r", 1), resolved_at: 7, resolved_by: human, resolved_by_comment: "cmt_a" } }));
    expect(c.store.threads.resolution("cmt_r")?.answer).toBe("cmt_a");
    await c.reopenThread("cmt_r", "key-6");
    expect(fake.calls.find((x) => x.method === "reopen_thread")?.params).toEqual({ root: "cmt_r" });
    c.applyEvent(event(8, "thread_reopened", { root: comment("cmt_r", 1) }));
    expect(c.store.threads.resolution("cmt_r")).toBeNull();
    // Both lists are complete here: the panel holds every reply, so nothing is read.
    c.wantThread("cmt_r");
    await settle();
    expect(fake.calls.some((x) => x.method === "list_thread")).toBe(false);
  });

  it("reads every page of a thread the lists do not hold yet, once", async () => {
    const { c, fake } = await loaded({
      // More comments left than one batch of comment pages holds: the thread reads its own replies.
      get_item: () => ({ item: detail(1, "", { comment_count: 5000 }), cursor: cursor(5) }),
      list_comments: () => page([comment("cmt_r", 1)], 5, "c2"),
      item_history: () => page([], 5, "h2"),
      list_thread: (params) => (params.after === undefined ? page([{ ...comment("cmt_a", 2), reply_to: "cmt_r" }], 6, "t2") : page([{ ...comment("cmt_b", 3), reply_to: "cmt_r" }], 6)),
    });
    c.wantThread("cmt_r");
    c.wantThread("cmt_r");
    // The reader is a lazy chunk: its import settles first.
    await vi.waitFor(() => expect(c.store.threadComplete("cmt_r")).toBe(true));
    await settle();
    expect(fake.calls.filter((x) => x.method === "list_thread").map((x) => x.params)).toEqual([{ root: "cmt_r", limit: 100 }, { root: "cmt_r", limit: 100, after: "t2" }]);
    expect(c.store.threads.repliesOf("cmt_r").map((r) => r.id)).toEqual(["cmt_a", "cmt_b"]);
    expect(c.store.threadComplete("cmt_r")).toBe(true);
  });

  it("pauses thread demand, late pages and scheduled retries during hosted access loss", async () => {
    let blocked = false;
    let answer: (value: unknown) => void = () => undefined;
    const timers: (() => void)[] = [];
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, "", { comment_count: 5000 }), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: () => page([comment("cmt_r", 1)], 5, "c2"),
      item_history: () => page([], 5, "h2"),
      list_thread: (_params, call) => {
        if (call === 1) throw new Error("temporary");
        if (call === 2) return new Promise((resolve) => (answer = resolve));
        return page([], 7);
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, {
      requiresGrant: true,
      writesBlocked: () => blocked,
      setTimer: (fn) => timers.push(fn),
    });
    const reads = () => fake.calls.filter(({ method }) => method === "list_thread");
    await c.load();
    c.wantThread("cmt_retry");
    await vi.waitFor(() => expect(timers).toHaveLength(1));
    c.wantThread("cmt_r");
    await vi.waitFor(() => expect(reads()).toHaveLength(2));
    blocked = true;
    c.wantThread("cmt_blocked");
    timers[0]?.();
    answer(page([{ ...comment("cmt_late", 2), reply_to: "cmt_r" }], 6, "next"));
    await settle();
    expect(reads()).toHaveLength(2);
    expect(c.store.threads.repliesOf("cmt_r")).toEqual([]);

    await c.load();
    blocked = false;
    c.wantThread("cmt_r");
    await vi.waitFor(() => expect(reads()).toHaveLength(3));
    c.dispose();
  });

  it("reads the threads asked after a reload when a comment page from before it settles late", async () => {
    let late: (value: unknown) => void = () => undefined;
    const { c, fake } = await loaded({
      get_item: () => ({ item: detail(1, "", { comment_count: 150 }), cursor: cursor(5) }),
      // The panel's own first page, before and after the reload; then the thread reader's pages.
      list_comments: (params, n) => {
        if (params.after === undefined) return n === 1 ? page([comment("cmt_r", 1)], 5, "old") : page([comment("cmt_r", 1), comment("cmt_s", 2)], 7, "new");
        if (params.after === "old") return new Promise((resolve) => (late = resolve));
        return page([{ ...comment("cmt_b", 3), reply_to: "cmt_s" }], 7);
      },
      item_history: () => page([], 5, "h2"),
      list_thread: () => page([], 7),
    });
    c.wantThread("cmt_r");
    await vi.waitFor(() => expect(fake.calls.some((x) => x.method === "list_comments" && x.params.after === "old")).toBe(true));
    // A reload while that page is in flight, and a root asked for in the new epoch.
    await c.load();
    await settle();
    c.wantThread("cmt_s");
    await settle();
    // The old epoch's page settles last: the reader starts again for the new epoch.
    late(page([{ ...comment("cmt_a", 2), reply_to: "cmt_r" }], 6));
    await vi.waitFor(() => expect(c.store.threadComplete("cmt_s")).toBe(true));
    expect(c.store.threads.repliesOf("cmt_s").map((r) => r.id)).toEqual(["cmt_b"]);
    // The old page applied nothing to the new timeline.
    expect(c.store.threads.repliesOf("cmt_r")).toEqual([]);
    expect(fake.calls.filter((x) => x.method === "list_comments").map((x) => x.params.after)).toEqual([undefined, "old", undefined, "new"]);
    expect(fake.calls.filter((x) => x.method === "list_comments").every((x) => x.params.newest_first === true)).toBe(true);
  });

  it("sends an owed reply file again with its first key, so the daemon replays it and the reply holds it once", async () => {
    const held: Attachment = { id: "att_one", board_id: boardId, item_id: itemId, comment_id: "cmt_mine", name: "one.txt", size: 3, content_type: "text/plain", sha256: "0".repeat(64), uploader: human, created_at: 9 };
    const sent: UploadMeta[] = [];
    // The daemon replays a known key: the second upload with "file-key" writes nothing new.
    const attachments: AttachmentTransport = {
      upload: async (meta) => {
        sent.push(meta);
        return { attachment: held, cursor: cursor(9), replayed: sent.filter((m) => m.idempotency_key === meta.idempotency_key).length > 1 };
      },
      download: () => Promise.reject(new Error("unused")),
    };
    const fake = fakeRpc({ get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }), get_board: () => boardInfo, list_comments: () => page([comment("cmt_r", 1)], 5), item_history: () => page([], 5), list_attachments: () => page([], 5), get_attachment: () => ({ attachment: held, cursor: cursor(9) }) });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { attachments });
    await c.load();
    await settle();
    const file = { name: "one.txt", blob: new Blob(["one"]), key: "file-key" };
    // The first upload lands, but its panel closed before it learned that; the next panel sends the owed file again.
    expect((await c.uploadAttachments([file], "cmt_mine")).attached.map((a) => a.id)).toEqual(["att_one"]);
    expect((await c.uploadAttachments([file], "cmt_mine")).attached.map((a) => a.id)).toEqual(["att_one"]);
    await settle();
    expect(sent.map((m) => m.idempotency_key)).toEqual(["file-key", "file-key"]);
    expect(sent.map((m) => m.comment)).toEqual(["cmt_mine", "cmt_mine"]);
    expect(c.store.attachments.forComment("cmt_mine").map((a) => a.id)).toEqual(["att_one"]);
    // A replayed answer is read again by id: a later panel that never saw the attachment's removal does not show it again.
    const gone = new ApiError({ code: "not_found", message: "no such attachment", retryable: false }, 404);
    const later = fakeRpc({ get_item: () => ({ item: detail(1, ""), cursor: cursor(10) }), get_board: () => boardInfo, list_comments: () => page([comment("cmt_r", 1)], 10), item_history: () => page([], 10), list_attachments: () => page([], 10), get_attachment: () => { throw gone; } });
    const next = new ItemController(later.rpc, `${boardId}#4`, boardId, { attachments });
    await next.load();
    await settle();
    await next.uploadAttachments([file], "cmt_mine");
    await settle();
    expect(sent.at(-1)?.idempotency_key).toBe("file-key");
    expect(later.calls.filter((x) => x.method === "get_attachment").map((x) => x.params)).toEqual([{ attachment: "att_one" }]);
    expect(next.store.attachments.forComment("cmt_mine")).toEqual([]);
  });

  it("resumes owed reply files with their original idempotency keys", async () => {
    // Import the upload logic without registering DOM listeners for the view.
    vi.doMock("solid-js/web", async (load) => ({
      ...(await load<typeof import("solid-js/web")>()),
      delegateEvents: () => undefined,
    }));
    const { payOwed } = await import("../views/Threads").finally(() => vi.doUnmock("solid-js/web"));
    const { keptThreadUi, releaseThreadUis } = await import("../views/threadRoot");
    const controller = new ItemController(fakeRpc({}).rpc, `${boardId}#4`, boardId);
    const upload = vi.spyOn(controller, "uploadAttachments").mockResolvedValue({ attached: [], failed: [] });
    const key = "owed-reply-test";
    const ui = keptThreadUi(key);
    const file = new File(["one"], "one.txt");
    ui.owed.push({ reply: "cmt_mine", board: boardId, files: [{ file, key: "original-file-key" }] });
    let frozen = true;
    const noop = () => undefined;
    const env: ThreadEnv = {
      controller, frozen: () => frozen, track: noop, now: () => 9,
      attach: { controller, track: noop, now: () => 9, self: human.id, admin: () => false, setNotice: noop, handled: () => false, preview: noop, dismissPreview: () => false },
      write: async () => false, mayWrite: () => false, presence: null, directory: undefined,
      waitingOn: noop, self: () => human, ui: () => ui, body: (entry) => entry.body, namer: (agent) => agent.name, agent: noop,
    };

    try {
      await payOwed(env, ui);
      expect(upload).not.toHaveBeenCalled();
      frozen = false;
      await payOwed(env, ui);
      expect(upload).toHaveBeenCalledExactlyOnceWith([{ name: "one.txt", blob: file, key: "original-file-key" }], "cmt_mine", boardId);
      expect(ui.owed).toEqual([]);
    } finally {
      ui.owed.length = 0;
      releaseThreadUis(new Map([[key, ui]]));
      controller.dispose();
    }
  });

  it.each(["item", "board"])("leaves queued files unsent when the hosted %s becomes unavailable during an upload", async (scope) => {
    const missing = new ApiError({ code: "not_found", message: "not found", retryable: false }, 404);
    let blocked = false;
    const fake = fakeRpc({
      get_item: () => {
        if (blocked && scope === "item") throw missing;
        return { item: detail(1, ""), cursor: cursor(5) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      list_attachments: () => page([], 5),
    });
    const attachment: Attachment = { id: "att_one", board_id: boardId, item_id: itemId, name: "one.txt", size: 3, content_type: "text/plain", sha256: "0".repeat(64), uploader: human, created_at: 9 };
    const written = { attachment, cursor: cursor(9), replayed: false };
    let complete = (): void => undefined;
    const upload = vi.fn<AttachmentTransport["upload"]>(async () => written).mockImplementationOnce(
      () => new Promise((resolve) => { complete = () => resolve(written); }),
    );
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, {
      attachments: { upload, download: () => Promise.reject(new Error("unused")) },
      requiresGrant: true,
      writesBlocked: () => scope === "board" && blocked,
    });
    await c.load();
    const files = ["one.txt", "two.txt", "three.txt"].map((name) => ({ name, blob: new Blob(["one"]), key: name }));
    const uploading = c.uploadAttachments(files);
    expect(c.uploadCount).toBe(3);
    blocked = true;
    if (scope === "item") await expect(c.load()).rejects.toBe(missing);
    complete();

    const outcome = await uploading;
    expect(upload.mock.calls.map(([meta]) => meta.name)).toEqual(["one.txt"]);
    expect(outcome.attached).toEqual([attachment]);
    expect(outcome.failed.map(({ name }) => name)).toEqual(["two.txt", "three.txt"]);
    expect(c.uploadCount).toBe(0);
    c.dispose();
  });

  it.each([false, true])("continues queued uploads during an ordinary reload (hosted: %s)", async (requiresGrant) => {
    const detailPage = { item: detail(1, ""), cursor: cursor(5) };
    let finishReload = (): void => undefined;
    const fake = fakeRpc({
      get_item: (_params, n) => n === 1 ? detailPage : new Promise((resolve) => { finishReload = () => resolve(detailPage); }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      list_attachments: () => page([], 5),
    });
    const attachment: Attachment = { id: "att_one", board_id: boardId, item_id: itemId, name: "one.txt", size: 3, content_type: "text/plain", sha256: "0".repeat(64), uploader: human, created_at: 9 };
    const written = { attachment, cursor: cursor(9), replayed: false };
    let finishUpload = (): void => undefined;
    const upload = vi.fn<AttachmentTransport["upload"]>(async () => written).mockImplementationOnce(
      () => new Promise((resolve) => { finishUpload = () => resolve(written); }),
    );
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, {
      attachments: { upload, download: () => Promise.reject(new Error("unused")) },
      requiresGrant,
    });
    await c.load();
    const uploading = c.uploadAttachments(["one.txt", "two.txt"].map((name) => ({ name, blob: new Blob(["one"]) })));
    const reloading = c.load();
    expect(c.reloading).toBe(true);
    finishUpload();
    const outcome = await uploading;
    finishReload();
    await reloading;

    expect(upload.mock.calls.map(([meta]) => meta.name)).toEqual(["one.txt", "two.txt"]);
    expect(outcome.attached).toHaveLength(2);
    expect(outcome.failed).toEqual([]);
    c.dispose();
  });

  it("sends the starting board id on each upload in a batch", async () => {
    const fake = fakeRpc({ get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }), get_board: () => boardInfo, list_comments: () => page([], 5), item_history: () => page([], 5), list_attachments: () => page([], 5) });
    const attachment: Attachment = { id: "att_one", board_id: boardId, item_id: itemId, name: "one.txt", size: 3, content_type: "text/plain", sha256: "0".repeat(64), uploader: human, created_at: 9 };
    const upload = vi.fn<AttachmentTransport["upload"]>(async () => ({ attachment, cursor: cursor(9), replayed: false }));
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { attachments: { upload, download: () => Promise.reject(new Error("unused")) } });
    await c.load();
    await c.uploadAttachments([{ name: "one.txt", blob: new Blob(["one"]) }]);
    expect((upload.mock.calls[0]?.[0] as { if_board?: string })?.if_board).toBe(boardId);
    const { uploadRequest } = await import("../api/attachmentUpload");
    const init = uploadRequest({ headers: (e?: Record<string, string>) => e ?? {} } as never, upload.mock.calls[0]![0], new Blob(["one"]));
    expect((init.headers as Record<string, string>)["X-Board-If-Board"]).toBe(boardId);
    c.dispose();
  });
});

// ---- The controller ----------------------------------------------------------

describe("ItemController", () => {
  const asked = { waiting_on: { id: "agt_me", name: "me" }, waiting_by: { id: "agt_h", name: "human" }, waiting_since: 100, waiting_question: "Ship it?" };
  const features = ["comment.if_version"];
  const waitReads = {
    get_board: () => boardInfo,
    list_comments: () => page([], 5),
    item_history: () => page([], 5),
  };

  it("confirms a missing attachment only for a not_found from the current epoch", async () => {
    let fail!: (error: ApiError) => void;
    const lookup = new Promise<never>((_, reject) => { fail = reject; });
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      list_attachments: () => page([], 5),
      get_attachment: () => lookup,
    });
    const unused = () => Promise.reject(new Error("unused"));
    const controller = new ItemController(fake.rpc, itemId, boardId, { attachments: { upload: unused, download: unused } });
    await controller.load();
    const stale = controller.fetchAttachment("att_one");
    await controller.load();
    const current = controller.fetchAttachment("att_one");
    fail(new ApiError({ code: "not_found", message: "no such attachment", retryable: false }, 404));
    expect(await stale).toBe(false);
    expect(await current).toBe("missing");
  });

  it("limits Ask someone else to the question that opened the form", async () => {
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(7, "", { ...asked, wait_id: "wqt_current" }), cursor: cursor(5) }),
      set_waiting: () => ({ item: card(8), cursor: cursor(6), replayed: false }),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    controller.store.applyWritten(card(8, { ...asked, wait_id: "wqt_current" }));
    await askQuestion(controller, "agt_other", "Ready?", "wqt_current");
    expect(fake.calls.find((call) => call.method === "set_waiting")?.params).toEqual({
      item: itemId, agent: "agt_other", question: "Ready?", replace: true, if_version: 8,
    });
    controller.store.applyWritten(card(9, { ...asked, wait_id: "wqt_new" }));
    expect(await askQuestion(controller, "agt_other", "Ready?", "wqt_current")).toBe("wqt_new");
    expect(fake.calls.filter((call) => call.method === "set_waiting")).toHaveLength(1);
    controller.store.applyWritten(card(10));
    await askQuestion(controller, "agt_other", "Ready?", "wqt_current");
    expect(fake.calls.filter((call) => call.method === "set_waiting")[1]?.params).toMatchObject({ replace: false, if_version: 10 });
  });

  const first = { wait_id: "w1", agent: asked.waiting_by, since: 20, question_preview: "Theirs?" };
  const second = { wait_id: "w2", agent: asked.waiting_on, asker: asked.waiting_by, since: 100, question_preview: "Ship it?" };
  const two = { waiting_on: first.agent, wait_id: first.wait_id, waiting_question: first.question_preview, waits: [first, second] };

  it("offers a retry when a failed load supersedes a read of the open questions", async () => {
    const waits = [first, { ...second, question_count: 2 }];
    const item = detail(7, "", { ...two, waits });
    for (const initial of [false, true]) {
      const failure = new Error("offline");
      let offline = false;
      const fake = fakeRpc({ ...waitReads, get_item: () => {
        if (offline) throw failure;
        return { item, cursor: cursor(7) };
      } });
      const controller = new ItemController(fake.rpc, itemId, boardId);
      if (initial) controller.store.applyWritten(card(7, { ...two, waits }));
      else await controller.load();
      let observed: ItemCard["waits"];
      controller.store.subscribe(() => { observed = controller.settledWaits; });
      const pending = controller.repull();
      offline = true;
      await expect(controller.load()).rejects.toBe(failure);
      expect(await pending).toBe(false);
      expect.soft(observed, initial ? "first load" : "reload").toEqual(waits);
      const reads = () => fake.calls.filter((call) => call.method === "get_item").length;
      const before = reads();
      offline = false;
      controller.retryQuestions(() => void controller.load());
      expect(reads()).toBe(before + 1);
      await settle();
      expect(controller.loadError).toBeNull();
    }
  });

  it("coalesces changes to waits without making the description stale", async () => {
    const fake = fakeRpc({ ...waitReads, get_item: () => ({ item: detail(7, "Text"), cursor: cursor(5) }) });
    const controller = new ItemController(fake.rpc, itemId, boardId);
    await controller.load();
    for (const version of [8, 9]) controller.applyEvent(event(version, "item_updated", { item: card(version, two), fields: ["waiting_on"] }));
    expect(controller.store.textStale).toBe(false);
    expect(fake.calls.filter((call) => call.method === "get_item")).toHaveLength(2);
  });

  it.each([false, true])("pins a non-first reply and refreshes after a clear (during write: %s)", async (duringWrite) => {
    const fake = fakeRpc({
      ...waitReads,
      get_item: (_, read) => ({ item: detail(7 + read, "", read < 3 ? two : { ...two, waits: [first] }), cursor: cursor(5 + read) }),
      add_comment: () => {
        if (duringWrite) throw conflict("wait_cleared");
        return { comment: comment("cmt_r", 2), comment_count: 1, cursor: cursor(9), replayed: false };
      },
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    const draft = { text: "Yes.", wait: waitIdentity(card(8, { ...two, ...asked, wait_id: "w2" })), key: new DraftKey(() => "reply-key") };
    const send = () => sendQuickReply(controller, draft, "agt_me", [...features, "wait.multi"]);
    if (!duringWrite) await send();
    await expect(send()).rejects.toThrow("The question changed");
    expect(fake.calls.find((call) => call.method === "add_comment")?.params).toMatchObject({ clear_wait: "w2", if_version: 9 });
    expect(controller.store.card?.waits).toEqual([first]);
    expect(draft.key.sent(draft.text, 12).params).toBe(12);
    expect(waitIdentity(card(11, { ...asked, wait_id: "w2", waiting_since: 200 }))).not.toBe(draft.wait);
    expect(draft.text).toBe("Yes.");
    expect(fake.calls.filter((call) => call.method === "add_comment")).toHaveLength(1);
  });

  it("adds without replace, confirms rewrites by recipient, and redirects only the observed sole own wait", async () => {
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(7, "", two), cursor: cursor(5) }),
      set_waiting: () => ({ item: card(8, two), cursor: cursor(6), replayed: false }),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    const multi = { self: asked.waiting_by.id };
    await askQuestion(controller, "third", "New?", undefined, multi);
    const rewrite = (expected?: string) => askQuestion(controller, "agt_me", "Again?", expected, multi);
    const confirmation = waitIdentity(second);
    expect(await rewrite()).toBe(confirmation);
    const restored = { ...second, since: 200 };
    controller.store.applyWritten(card(9, { ...two, waits: [first] }));
    controller.store.applyWritten(card(10, { ...two, waits: [first, restored] }));
    const fresh = waitIdentity(restored);
    expect(fresh).not.toBe(confirmation);
    expect(await rewrite(confirmation)).toBe(fresh);
    await rewrite(fresh);
    const redirect = (key = fresh) => askQuestion(controller, "third", "Move?", undefined, { ...multi, redirect: key });
    await expect(redirect(confirmation)).rejects.toThrow();
    await redirect();
    controller.store.applyWritten(card(11, { ...two, waits: [first, { ...second, wait_id: "w3" }] }));
    await expect(redirect()).rejects.toThrow();
    controller.store.applyWritten(card(12));
    await expect(rewrite(fresh)).rejects.toThrow("changed");
    const writes = fake.calls.filter((call) => call.method === "set_waiting");
    expect(writes.map((call) => call.params.replace)).toEqual([undefined, undefined, true]);
    expect(writes[1]?.params.if_version).toBe(10);
  });

  it("guards Clear with the loaded version", async () => {
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(7, "", asked), cursor: cursor(5) }),
      clear_waiting: () => ({ item: card(8), cursor: cursor(6), replayed: false }),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    await controller.clearWaiting();
    expect(fake.calls.find((call) => call.method === "clear_waiting")?.params).toEqual({ item: itemId, if_version: 7 });
    // Bound to the rendered wait: its id and the version taken at the press, not what the panel holds at send.
    controller.store.applyWritten(card(9, { ...two, wait_id: "wqt_replacement" }));
    await controller.clearWaiting({ wait: "wqt_rendered", version: 7 });
    expect(fake.calls.filter((call) => call.method === "clear_waiting").at(-1)?.params).toEqual({ item: itemId, wait: "wqt_rendered", if_version: 7 });
  });

  it.each([
    { role: "recipient", self: "agt_me", label: "Clear" },
    { role: "asker", self: "agt_h", label: "Withdraw" },
    { role: "third party", label: "Clear…" },
    { role: "third party who cancels", label: "Clear…", cancel: true },
    { role: "third party after a live item update", label: "Clear…", update: true },
    { role: "third party without a wait ID", unnamed: true },
    { role: "third party without wait.guard", unsupported: true },
    { role: "third party with unknown membership", unconfirmed: true },
  ])("chooses the wait clear action for the $role", async ({ self, label, cancel, update, unnamed, unsupported, unconfirmed }) => {
    const wait = unnamed ? undefined : "wqt_rendered";
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(7, "", { ...asked, wait_id: wait }), cursor: cursor(5) }),
      clear_waiting: () => ({ item: card(8), cursor: cursor(6), replayed: false }),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    const clear = vi.fn((target: ClearWaitTarget, _verb?: string) => controller.clearWaiting(target));
    const confirm = vi.fn<(apply: () => void) => void>();
    const features = unsupported ? ["wait.identity"] : ["wait.identity", "wait.guard"];
    const action = waitClearAction(controller.store.card ?? undefined, self ?? "agt_other", features, clear, unconfirmed ? undefined : confirm);
    expect(action?.label).toBe(label);
    action?.run();
    if (label === "Clear…") {
      expect(confirm).toHaveBeenCalledOnce();
      expect(fake.calls.filter((call) => call.method === "clear_waiting")).toEqual([]);
      if (update) controller.store.applyWritten(card(9, { ...asked, wait_id: "wqt_replacement" }));
      if (!cancel) confirm.mock.calls[0]?.[0]();
    } else {
      expect(confirm).not.toHaveBeenCalled();
    }
    await clear.mock.results[0]?.value;
    const writes = fake.calls.filter((call) => call.method === "clear_waiting");
    if (label === "Withdraw") expect(clear).toHaveBeenCalledWith(expect.anything(), "withdraw");
    expect(writes.map(({ params }) => params)).toEqual(label && !cancel ? [{
      item: itemId, wait, if_version: 7, force: label === "Clear…" ? true : undefined,
    }] : []);
  });

  it("keeps Clear for a plain wait without a wait id, with the version only", async () => {
    // A plain wait without a wait id keeps its Clear.
    expect(asked).not.toHaveProperty("wait_id");
    expect(waitIdentity(card(7, asked))).not.toBe("");
    expect(waitIdentity(card(7, asked))).not.toBe(waitIdentity(card(7, { ...asked, waiting_question: "Ship it now?" })));
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(7, "", asked), cursor: cursor(5) }),
      clear_waiting: () => ({ item: card(8), cursor: cursor(6), replayed: false }),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    // Without a wait id the press sends the version only.
    await controller.clearWaiting({ version: 7 });
    expect(fake.calls.find((call) => call.method === "clear_waiting")?.params).toEqual({ item: itemId, if_version: 7 });
  });

  it.each(["current", "caught up", "still behind"] as const)("checks the exact preflight version (%s)", async (readState) => {
    let controller: ItemController;
    const fake = fakeRpc({
      ...waitReads,
      get_item: (_params, read) => {
        if (read === 2 && readState !== "current") controller.store.applyWritten(card(9, asked));
        const version = read === 1 ? 7 : read === 3 && readState === "caught up" ? 11 : 8;
        return { item: detail(version, "", asked), cursor: cursor(4 + read) };
      },
      add_comment: () => ({ comment: comment("cmt_r", 2), comment_count: 1, cursor: cursor(9), replayed: false }),
    });
    controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    const draft = { text: "Yes.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => "reply-key") };
    const sending = sendQuickReply(controller, draft, "agt_me", features);
    if (readState === "still behind") await expect(sending).rejects.toThrow("The item changed");
    else await sending;
    expect(fake.calls.filter((call) => call.method === "get_item" || call.method === "add_comment").map((call) => call.method)).toEqual([
      "get_item", "get_item", ...(readState === "current" ? [] : ["get_item"]), ...(readState === "still behind" ? [] : ["add_comment"]),
    ]);
    expect(fake.calls.find((call) => call.method === "add_comment")?.params.if_version).toBe(readState === "current" ? 8 : readState === "caught up" ? 11 : undefined);
  });

  it("keeps an earlier text draft when only the wait id changed", async () => {
    const first = { ...asked, wait_id: "wqt_first" };
    // The replacement has the same asker, question and time: only the wait id differs.
    const second = { ...asked, wait_id: "wqt_second" };
    let current = first;
    let version = 7;
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(version, "", current), cursor: cursor(version) }),
      add_comment: () => ({ comment: comment("cmt_r", 2), comment_count: 1, cursor: cursor(9), replayed: false }),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    const form = "replaced-question";
    let keyCount = 0;
    // The draft is typed, and saved in the page's drafts, before the replacement arrives.
    const earlier = { text: "First answer.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => `key-${++keyCount}`) };
    saveReplyDraft(replyDrafts, form, earlier.wait, earlier);
    current = second;
    version = 8;
    await expect(sendQuickReply(controller, earlier, "agt_me", features)).rejects.toThrow("The question changed");
    expect(fake.calls.some((call) => call.method === "add_comment")).toBe(false);
    const replacement = waitIdentity(controller.store.card);
    expect(replacement).not.toBe(earlier.wait);
    // The earlier draft stays; the replacement starts empty, with its own key.
    expect(replyDrafts.get(form)).toEqual([earlier]);
    const fresh = editReplyDraft(replyDrafts.get(form) ?? [], replacement, "");
    expect(fresh.text).toBe("");
    expect(fresh.key).not.toBe(earlier.key);
    const typed = editReplyDraft(replyDrafts.get(form) ?? [], replacement, "Second answer.");
    saveReplyDraft(replyDrafts, form, replacement, typed);
    expect(replyDrafts.get(form)?.map((kept) => [kept.wait, kept.text])).toEqual([[earlier.wait, "First answer."], [replacement, "Second answer."]]);
    // Remove: the earlier draft goes, the replacement's stays and sends at its own version.
    saveReplyDraft(replyDrafts, form, earlier.wait);
    expect(replyDrafts.get(form)).toEqual([typed]);
    await sendQuickReply(controller, typed, "agt_me", features);
    expect(fake.calls.find((call) => call.method === "add_comment")?.params).toMatchObject({ body: "Second answer.", if_version: 8 });
    replyDrafts.delete(form);
  });

  it.each(["same wait", "replacement", "failed read"] as const)("keeps the draft and settles the reply key before the conflict refresh (%s)", async (refresh) => {
    const keys: Array<string | undefined> = [];
    let keyCount = 0;
    const key = new DraftKey(() => `key-${++keyCount}`);
    const text = "Yes.";
    let keyAtRefresh: string | undefined;
    const fake = fakeRpc({
      ...waitReads,
      get_item: (_params, read) => {
        if (read === 3) {
          keyAtRefresh = key.for(text);
          if (refresh === "failed read") throw new Error("refresh failed");
        }
        const wait = read >= 3 && refresh === "replacement" ? { ...asked, waiting_question: "Ship it now?" } : asked;
        return { item: detail(6 + read, read >= 3 ? "Updated" : "Before", wait), cursor: cursor(4 + read) };
      },
      add_comment: (_params, write) => {
        if (write === 1) throw conflict("version_mismatch");
        return { comment: comment("cmt_r", 2), comment_count: 1, cursor: cursor(10), replayed: false };
      },
    });
    const rpc: Rpc = (method, params, signal, meta) => {
      if (method === "add_comment") keys.push(meta?.idempotency_key);
      return fake.rpc(method, params, signal, meta);
    };
    const controller = new ItemController(rpc, `${boardId}#4`, boardId);
    await controller.load();
    const wait = waitIdentity(controller.store.card);
    const draft = { wait, text, key };
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow(refresh === "replacement" ? "The question changed" : "The item changed");
    expect(keyAtRefresh).toBe("key-2");
    expect(keys).toEqual(["key-1"]);
    expect(draft).toMatchObject({ wait, text });
    expect(controller.store.commentCount).toBe(0);
    expect(controller.store.description).toBe(refresh === "failed read" ? "Before" : "Updated");
    if (refresh !== "replacement") {
      await sendQuickReply(controller, draft, "agt_me", features);
      expect(keys).toEqual(["key-1", "key-2"]);
      expect(fake.calls.filter((call) => call.method === "add_comment").at(-1)?.params.if_version).toBe(10);
    }
  });

  it("refuses a quick reply without the daemon's comment.if_version: no add_comment, the draft kept", async () => {
    const fake = fakeRpc({ ...waitReads, get_item: () => ({ item: detail(7, "", asked), cursor: cursor(5) }) });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    const draft = { text: "Yes.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => "reply-key") };
    for (const missing of [undefined, [], ["comment.threads"]]) {
      await expect(sendQuickReply(controller, draft, "agt_me", missing)).rejects.toThrow("This reply needs a daemon that checks the item version. Use the comment box.");
    }
    expect(fake.calls.some((call) => call.method === "add_comment")).toBe(false);
    expect(draft).toMatchObject({ text: "Yes.", wait: waitIdentity(controller.store.card) });
  });

  it("keeps the editor's blank text when the draft of another wait is removed", () => {
    const blank = blankAfterSave(null, "wait-new", { wait: "wait-new", text: " ", key: new DraftKey() });
    expect(blank).toEqual({ wait: "wait-new", text: " " });
    expect(blankAfterSave(blank, "wait-old")).toBe(blank);
    expect(blankAfterSave(blank, "wait-new")).toBeNull();
    expect(blankAfterSave(blank, "wait-new", { wait: "wait-new", text: "Yes.", key: new DraftKey() })).toBeNull();
  });

  it("keeps the key and its first version after an inconclusive preflight", async () => {
    let version = 8;
    let readVersion = 8;
    const sent: Array<[string | undefined, number | undefined]> = [];
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(readVersion, "", asked), cursor: cursor(readVersion) }),
      add_comment: (params) => {
        if (sent.length === 1) throw new Error("response lost");
        if ((params as { if_version?: number }).if_version !== version) throw conflict("version_mismatch");
        return { comment: comment("cmt_r", 8, "Yes."), comment_count: 1, cursor: cursor(11), replayed: false };
      },
    });
    const rpc: Rpc = (method, params, signal, meta) => {
      if (method === "add_comment") sent.push([meta?.idempotency_key, (params as { if_version?: number }).if_version]);
      return fake.rpc(method, params, signal, meta);
    };
    const controller = new ItemController(rpc, `${boardId}#4`, boardId);
    await controller.load();
    let keys = 0;
    const draft = { text: "Yes.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => `key-${++keys}`) };
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("response lost");
    // The panel holds a newer version and both reads stay behind: nothing is sent, the key stays.
    version = 10;
    controller.store.applyWritten(card(10, asked));
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("The item changed");
    expect(sent).toHaveLength(1);
    // The reads catch up: the retry carries the first key and its first version, and the item changed since.
    readVersion = 10;
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("The item changed");
    expect(sent).toEqual([["key-1", 8], ["key-1", 8]]);
  });

  it("never sends a bound version ahead of its verified read", async () => {
    let version = 8;
    const sent: Array<[string | undefined, number | undefined]> = [];
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => ({ item: detail(version, "", asked), cursor: cursor(version) }),
      add_comment: (params) => {
        if (sent.length === 1) throw new Error("response lost");
        if ((params as { if_version?: number }).if_version !== version) throw conflict("version_mismatch");
        return { comment: comment("cmt_r", 8, "Yes."), comment_count: 1, cursor: cursor(12), replayed: false };
      },
    });
    const rpc: Rpc = (method, params, signal, meta) => {
      if (method === "add_comment") sent.push([meta?.idempotency_key, (params as { if_version?: number }).if_version]);
      return fake.rpc(method, params, signal, meta);
    };
    const controller = new ItemController(rpc, `${boardId}#4`, boardId);
    await controller.load();
    let keys = 0;
    const draft = { text: "Yes.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => `key-${++keys}`) };
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("response lost");
    // A reload brings the item back at a lower version, with the same wait.
    version = 7;
    controller.store.adoptReload(detail(7, "", asked), cursor(7));
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("The item changed");
    expect(sent).toEqual([["key-1", 8]]);
    // The next send is a new attempt at the version it read.
    await sendQuickReply(controller, draft, "agt_me", features);
    expect(sent).toEqual([["key-1", 8], ["key-2", 7]]);
  });

  it("settles nothing on a stale read that shows another wait", async () => {
    let version = 8;
    let stale = false;
    const sent: Array<[string | undefined, number | undefined]> = [];
    const fake = fakeRpc({
      ...waitReads,
      // A stale read: behind the panel and showing no wait.
      get_item: () => (stale ? { item: detail(8, ""), cursor: cursor(8) } : { item: detail(version, "", asked), cursor: cursor(version) }),
      add_comment: (params) => {
        if (sent.length === 1) throw new Error("response lost");
        if ((params as { if_version?: number }).if_version !== version) throw conflict("version_mismatch");
        return { comment: comment("cmt_r", 8, "Yes."), comment_count: 1, cursor: cursor(12), replayed: false };
      },
    });
    const rpc: Rpc = (method, params, signal, meta) => {
      if (method === "add_comment") sent.push([meta?.idempotency_key, (params as { if_version?: number }).if_version]);
      return fake.rpc(method, params, signal, meta);
    };
    const controller = new ItemController(rpc, `${boardId}#4`, boardId);
    await controller.load();
    let keys = 0;
    const draft = { text: "Yes.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => `key-${++keys}`) };
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("response lost");
    version = 10;
    controller.store.applyWritten(card(10, asked));
    stale = true;
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("The item changed");
    expect(sent).toHaveLength(1);
    // The reads catch up with the same wait: the retry carries the first key and its first version.
    stale = false;
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("The item changed");
    expect(sent).toEqual([["key-1", 8], ["key-1", 8]]);
  });

  it("reports a failed preflight read as that failure, not as a reload", async () => {
    let reads = 0;
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => {
        reads += 1;
        if (reads > 1) throw new Error("network down");
        return { item: detail(7, "", asked), cursor: cursor(5) };
      },
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    const draft = { text: "Yes.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => "reply-key") };
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("network down");
    expect(fake.calls.some((call) => call.method === "add_comment")).toBe(false);
  });

  // A lost answer: one key always carries the params it was first sent with, its version too.
  it.each(["committed", "commits during the retry", "never written"] as const)("handles a lost reply answer (%s)", async (first) => {
    const saved = { comment: comment("cmt_r", 8, "Yes."), comment_count: 1, cursor: cursor(8) };
    let version = 8;
    let open = true;
    let commitFirst = (): void => undefined;
    const committed = new Map<string | undefined, unknown>();
    const sent: Array<{ key: string | undefined; params: unknown }> = [];
    const commit = (key: string | undefined, params: unknown): void => {
      committed.set(key, params);
      open = false;
      version += 1;
    };
    const fake = fakeRpc({
      ...waitReads,
      get_item: () => {
        const read = { item: detail(version, "", open ? asked : { comment_count: 1 }), cursor: cursor(version) };
        // The first write lands during the retry.
        commitFirst();
        commitFirst = () => undefined;
        return read;
      },
      add_comment: (params) => {
        const { key } = sent.at(-1) as { key: string | undefined };
        if (committed.has(key)) {
          expect(params).toEqual(committed.get(key));
          return { ...saved, replayed: true };
        }
        if ((params as { if_version?: number }).if_version !== version) throw conflict("version_mismatch");
        if (sent.length === 1) {
          if (first === "committed") commit(key, params);
          if (first === "commits during the retry") commitFirst = () => commit(key, params);
          throw new Error("response lost");
        }
        commit(key, params);
        return { ...saved, replayed: false };
      },
    });
    const rpc: Rpc = (method, params, signal, meta) => {
      if (method === "add_comment") sent.push({ key: meta?.idempotency_key, params });
      return fake.rpc(method, params, signal, meta);
    };
    const controller = new ItemController(rpc, `${boardId}#4`, boardId);
    await controller.load();
    let keys = 0;
    const draft = { text: "Yes.", wait: waitIdentity(controller.store.card), key: new DraftKey(() => `key-${++keys}`) };
    await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("response lost");
    if (first === "committed") {
      // The reply ended the wait: the next send reads it closed and sends nothing.
      await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("The question changed");
      expect(sent.map((s) => s.key)).toEqual(["key-1"]);
      expect(draft.text).toBe("Yes.");
    } else if (first === "commits during the retry") {
      // The retry read the open wait, the first write landed, and the retry replays it with the same params.
      await expect(sendQuickReply(controller, draft, "agt_me", features)).resolves.toEqual({ ...saved, replayed: true });
      expect(sent.map((s) => s.key)).toEqual(["key-1", "key-1"]);
      expect(sent[1]?.params).toEqual(sent[0]?.params);
    } else {
      // Never written; an edit moves the item on while the wait stays open. The same key resends its first
      // version (refused), and only a new attempt, with a new key, sends the current version.
      version = 9;
      controller.store.applyWritten(card(9, asked));
      await expect(sendQuickReply(controller, draft, "agt_me", features)).rejects.toThrow("The item changed");
      await expect(sendQuickReply(controller, draft, "agt_me", features)).resolves.toEqual({ ...saved, replayed: false });
      expect(sent.map((s) => [s.key, (s.params as { if_version?: number }).if_version])).toEqual([["key-1", 8], ["key-1", 8], ["key-2", 9]]);
    }
    expect(committed.size).toBe(1);
  });

  it("loads the item, comments and history, and replays events received while loading", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: () => new Promise((resolve) => (answer = resolve)),
      get_board: () => boardInfo,
      list_comments: () => page([comment("cmt_a", 1)], 5),
      item_history: () => page([event(1, "item_created", { item: card(1) })], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    const loading = c.load();
    await settle();
    expect(fake.calls[0]).toEqual({ method: "get_item", params: { item: `${boardId}#4` } });
    // The stream is ahead of the read: this move must not be lost.
    c.applyEvent(event(6, "item_moved", { item: card(2, { status_id: doing }), from_status: todo }));
    answer({ item: detail(1, "hello"), cursor: cursor(5) });
    await loading;
    await settle();
    expect(c.store.card?.status_id).toBe(doing);
    expect(c.store.description).toBe("hello");
    expect(c.statusName(doing)).toBe("Doing");
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a"]);
    expect(fake.calls.find((x) => x.method === "list_comments")?.params).toEqual({ item: itemId, limit: COMMENT_PAGE, newest_first: true });
    expect(fake.calls.find((x) => x.method === "item_history")?.params).toEqual({ item: itemId, limit: HISTORY_PAGE, newest_first: true });
    // The move event arrived after the history page's cursor and the first page is in: shown.
    expect(c.store.history.items.map((e) => e.seq)).toEqual([1, 6]);
  });

  it("refreshes an authorized dependency recount at the same item version", async () => {
    const fake = fakeRpc({
      get_item: (_params, call) => ({ item: detail(1, "", { dep_count: 1, open_deps: call === 1 ? 1 : 0 }), cursor: cursor(call) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 1),
      item_history: () => page([], 1),
    });
    const panel = new ItemController(fake.rpc, itemId, boardId);
    await panel.load();
    panel.applyEvent(event(2, "item_updated", {
      item: card(1), fields: [], dependency_counts_omitted: true, dependency_recount_boards: ["brd_other"],
    }));
    await settle();
    expect(fake.calls.filter((call) => call.method === "get_item")).toHaveLength(2);
    expect(panel.store.card).toMatchObject({ version: 1, dep_count: 1, open_deps: 0 });
    // A delayed read of the earlier projection cannot replace the newer counts.
    panel.store.applyDetail(detail(1, "", { dep_count: 1, open_deps: 1 }), cursor(1));
    expect(panel.store.card?.open_deps).toBe(0);
  });

  it("retries expired history pagination from the first page", async () => {
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: ({ after }) => {
        if (after !== undefined) throw new ApiError({ code: "snapshot_required", message: "Reload", retryable: false }, 410);
        return page([], 5, "expired");
      },
    });
    const controller = new ItemController(fake.rpc, itemId, boardId);
    await controller.load();
    await settle();
    await controller.loadMoreHistory();
    await controller.loadMoreHistory();
    expect(fake.calls.filter((call) => call.method === "item_history").map((call) => call.params.after))
      .toEqual([undefined, "expired", undefined]);
  });

  it("uses project page sizes for a project and pages older with each list's own token", async () => {
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, "", { id: "prj_1", kind: "project" }), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: (params) => (params.after === undefined ? page([comment("cmt_b", 2)], 5, "c-older") : page([comment("cmt_a", 1)], 5)),
      item_history: (params) =>
        params.after === undefined
          ? page([event(3, "item_moved", { item: card(3, { id: "prj_1", kind: "project" }) })], 5, "h-older-1")
          : params.after === "h-older-1"
            ? page([event(2, "item_updated", { item: card(2, { id: "prj_1", kind: "project" }) })], 5, "h-older-2")
            : page([event(1, "item_created", { item: card(1, { id: "prj_1", kind: "project" }) })], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    expect(fake.calls.find((x) => x.method === "list_comments")?.params).toEqual({ item: "prj_1", limit: PROJECT_COMMENT_PAGE, newest_first: true });
    expect(fake.calls.find((x) => x.method === "item_history")?.params).toEqual({ item: "prj_1", limit: PROJECT_HISTORY_PAGE, newest_first: true });
    expect(c.store.comments.complete).toBe(false);
    expect(c.store.history.complete).toBe(false);
    // First loadOlder sends both tokens.
    await c.loadOlder();
    expect(fake.calls.filter((x) => x.method === "list_comments").map((x) => x.params.after)).toEqual([undefined, "c-older"]);
    expect(fake.calls.filter((x) => x.method === "item_history").map((x) => x.params.after)).toEqual([undefined, "h-older-1"]);
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a", "cmt_b"]);
    expect(c.store.comments.complete).toBe(true);
    // Second loadOlder pages only history because comments has no `next`.
    await c.loadOlder();
    expect(fake.calls.filter((x) => x.method === "list_comments")).toHaveLength(2);
    expect(fake.calls.filter((x) => x.method === "item_history").map((x) => x.params.after)).toEqual([undefined, "h-older-1", "h-older-2"]);
    expect(c.store.history.items.map((e) => e.seq)).toEqual([1, 2, 3]);
    expect(c.store.history.complete).toBe(true);
  });

  it("saves a description with if_version and keeps its text", async () => {
    const fake = fakeRpc({
      get_item: () => ({ item: detail(3, "old"), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: () => ({ item: card(4), created: false, cursor: cursor(6), replayed: false }),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const result = await c.saveDescription("new", { text: "old", version: 3, timeline: 0 });
    expect(result).toEqual({ ok: true });
    expect(fake.calls.find((x) => x.method === "update_item")?.params).toEqual({ item: itemId, description: "new", if_version: 3 });
    expect(c.store.description).toBe("new");
    expect(c.store.descriptionVersion).toBe(4);
    expect(c.store.textStale).toBe(false);
  });

  it("sets the due date under its idempotency key and if_version, and passes a version conflict through", async () => {
    const fake = fakeRpc({
      get_item: () => ({ item: detail(3, "old"), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: (params) => {
        if (params.if_version !== 3) throw conflict("version_mismatch");
        return { item: card(4, { due: "2026-11-20" }), created: false, cursor: cursor(6), replayed: false };
      },
    });
    const metas: unknown[] = [];
    const rpc = ((method, params, signal, meta) => {
      metas.push(meta);
      return fake.rpc(method, params, signal, meta);
    }) as Rpc;
    const c = new ItemController(rpc, `${boardId}#4`, boardId);
    await c.load();
    expect((await c.setDue("2026-11-20", "due-key", 3)).due).toBe("2026-11-20");
    const set = fake.calls.findIndex((x) => x.method === "update_item");
    expect(fake.calls[set]?.params).toEqual({ item: itemId, due: "2026-11-20", if_version: 3 });
    expect(metas[set]).toEqual({ idempotency_key: "due-key" });
    // A stale version is the daemon's conflict, not a write: the caller sees it.
    await expect(c.setDue(null, "clear-key", 2)).rejects.toMatchObject({ code: "conflict" });
    expect(fake.calls.filter((x) => x.method === "update_item").at(-1)?.params).toEqual({ item: itemId, due: null, if_version: 2 });
    expect(metas.at(-1)).toEqual({ idempotency_key: "clear-key" });
  });

  it("on a conflict shows the newer text (the draft stays the caller's)", async () => {
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(3, "old"), cursor: cursor(5) } : { item: detail(4, "theirs"), cursor: cursor(6) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: () => {
        throw conflict("version_mismatch");
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const result = await c.saveDescription("mine", { text: "old", version: 3, timeline: 0 });
    expect(result).toEqual({ ok: false, conflict: true, reason: "changed" });
    expect(c.store.description).toBe("theirs");
    expect(c.store.descriptionVersion).toBe(4);
    expect(fake.calls.filter((x) => x.method === "update_item")).toHaveLength(1);
  });

  it("retries once when the conflict left the description unchanged", async () => {
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(3, "old"), cursor: cursor(5) } : { item: detail(5, "old", { status_id: doing }), cursor: cursor(7) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: (params) => {
        if (params.if_version === 3) throw conflict("version_mismatch");
        return { item: card(6, { status_id: doing }), created: false, cursor: cursor(8), replayed: false };
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    expect(await c.saveDescription("mine", { text: "old", version: 3, timeline: 0 })).toEqual({ ok: true });
    expect(fake.calls.filter((x) => x.method === "update_item").map((x) => x.params.if_version)).toEqual([3, 5]);
    expect(c.store.description).toBe("mine");
  });

  it("renames with if_version: retries once when only another field changed, else reports the newer title", async () => {
    let reads = 0;
    const fake = fakeRpc({
      get_item: () => {
        reads += 1;
        if (reads === 1) return { item: detail(3, "d", { title: "Old" }), cursor: cursor(5) };
        if (reads === 2) return { item: detail(4, "d", { title: "Old", status_id: doing }), cursor: cursor(6) };
        if (reads === 3) return { item: detail(5, "d", { title: "Mine @bob", status_id: doing }), cursor: cursor(8) };
        return { item: detail(7, "d", { title: "Theirs" }), cursor: cursor(9) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: (params) => {
        if (params.if_version !== 4) throw conflict("version_mismatch");
        return { item: card(5, { title: "Mine @bob", status_id: doing }), created: false, cursor: cursor(7), replayed: false, unresolved_mentions: [{ name: "bob", reason: "unknown" }] };
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const base = c.titleBase();
    expect(base).toEqual({ title: "Old", version: 3, timeline: 0 });
    // Another field changed: retried on the newer version, and the answer's mention outcome passed on.
    expect(await c.saveTitle("Mine @bob", base!)).toEqual({ ok: true, outcome: { unresolved_mentions: [{ name: "bob", reason: "unknown" }] } });
    expect(fake.calls.filter((x) => x.method === "update_item").map((x) => [x.params.title, x.params.if_version])).toEqual([["Mine @bob", 3], ["Mine @bob", 4]]);
    expect(c.store.card?.title).toBe("Mine @bob");
    // A title with an @ wants its mentions: a re-read follows (and satisfies it).
    await settle();
    expect(reads).toBe(3);
    expect(c.store.mentionsStale).toBe(false);
    // The title itself changed meanwhile: not retried, the newer title is held for review.
    expect(await c.saveTitle("Again", { title: "Mine @bob", version: 5, timeline: 0 })).toEqual({ ok: false, conflict: true, reason: "changed" });
    expect(c.store.card?.title).toBe("Theirs");
    expect(fake.calls.filter((x) => x.method === "update_item")).toHaveLength(3);
  });

  it("passes other errors through (a non-member gets the join prompt from the view)", async () => {
    const notMember = conflict("not_a_member");
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: () => {
        throw notMember;
      },
      add_comment: () => {
        throw notMember;
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    expect(await c.saveDescription("x", { text: "", version: 1, timeline: 0 })).toEqual({ ok: false, conflict: false, error: notMember });
    await expect(c.addComment("hi", "progress")).rejects.toBe(notMember);
  });

  it("adds comments, links and subscribers, re-pulling links it cannot know exactly", async () => {
    const link = { kind: "pr" as const, target: "https://example.com/pr/1" };
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(1, "d"), cursor: cursor(5) } : { item: detail(2, "d", { links: [link] }), cursor: cursor(6) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      add_comment: (params) => ({ comment: { ...comment("cmt_mine", 9, String(params.body)), kind: params.kind }, comment_count: 1, cursor: cursor(7), replayed: false }),
      update_item: () => ({ item: card(2), created: false, cursor: cursor(6), replayed: false }),
      add_subscribers: () => ({ item: card(3, { subscriber_ids: ["agt_r"], subscriber_count: 1 }), created: false, cursor: cursor(8), replayed: false }),
      set_owner: (params) => ({ item: card(4, { owner: { id: String(params.owner), name: "builder" }, subscriber_ids: ["agt_r"], subscriber_count: 1 }), created: false, cursor: cursor(9), replayed: false }),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    await c.addComment("progress!", "progress");
    expect(c.store.comments.items.map((x) => [x.id, x.kind])).toEqual([["cmt_mine", "progress"]]);
    expect(c.store.commentCount).toBe(1);
    await c.addLink(link);
    expect(fake.calls.find((x) => x.method === "update_item")?.params).toEqual({ item: itemId, add_links: [link] });
    expect(c.store.links).toEqual([link]);
    await c.addSubscribers(["agt_r"]);
    const ownerVersion = c.store.card?.version ?? 0;
    await c.setOwner("agt_b", undefined, ownerVersion);
    expect(c.store.card?.owner?.id).toBe("agt_b");
    expect(c.store.card?.subscriber_ids).toEqual(["agt_r"]);
    expect(fake.calls.find((x) => x.method === "set_owner")?.params).toEqual({ item: itemId, owner: "agt_b", if_version: ownerVersion });
  });

  it("stops at item_deleted and on a changed store", async () => {
    const fresh = () =>
      fakeRpc({
        get_item: (_p, n) => ({ item: detail(1, ""), cursor: n === 1 ? cursor(5) : cursor(5, "dbs_new") }),
        get_board: () => boardInfo,
        list_comments: () => page([], 5),
        item_history: () => page([], 5),
      });
    const deletedCase = new ItemController(fresh().rpc, `${boardId}#4`, boardId);
    await deletedCase.load();
    deletedCase.applyEvent(event(6, "item_deleted", { item_id: itemId }, { item: undefined }));
    expect(deletedCase.store.deleted).toBe(true);
    expect(deletedCase.isDisposed).toBe(true);

    const restored = new ItemController(fresh().rpc, `${boardId}#4`, boardId);
    await restored.load();
    await restored.load();
    expect(restored.isDisposed).toBe(true);
  });

  it("reports a missing item as the load error", async () => {
    const missing = new ApiError({ code: "not_found", message: "no item", retryable: false }, 404);
    const fake = fakeRpc({
      get_item: () => {
        throw missing;
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#99`, boardId);
    await expect(c.load()).rejects.toBe(missing);
    expect(c.loadError).toBe(missing);
  });
});

// ---- Board controller: instructions and drop messages -------------------------

describe("BoardController: instructions editor and move messages", () => {
  const view = (version: number, instructions = "v1") => ({
    board: { ...boardInfo.board, version, instructions_version: version, instructions },
    columns: [
      { status: boardInfo.task_statuses[0], items: [card(1)], total: 1 },
      { status: boardInfo.task_statuses[1], items: [], total: 0 },
    ],
    cursor: cursor(5),
  });

  it("saves instructions when the version is still the editor's base", async () => {
    const fake = fakeRpc({
      get_board_view: () => view(1),
      list_members: () => ({ items: [], cursor: cursor(5) }),
      get_board: () => ({ ...boardInfo, board: { ...boardInfo.board, instructions: "v1" }, cursor: cursor(6) }),
      update_board: (params) => ({ ...boardInfo, board: { ...boardInfo.board, version: 2, instructions_version: 2, instructions: params.instructions }, cursor: cursor(7), replayed: false }),
    });
    const c = new BoardController(fake.rpc, "web", { self: "agt_h" });
    await c.load();
    expect(await saveInstructions(c, "v2 text", 1)).toEqual({ ok: true, version: 2 });
    expect(fake.calls.find((x) => x.method === "update_board")?.params).toEqual({ board: boardId, instructions: "v2 text" });
    expect(c.store.board()?.instructions).toBe("v2 text");
    expect(c.store.board()?.instructions_version).toBe(2);
  });

  it("reports a newer version as a conflict without writing", async () => {
    const fake = fakeRpc({
      get_board_view: () => view(1),
      list_members: () => ({ items: [], cursor: cursor(5) }),
      get_board: () => ({ ...boardInfo, board: { ...boardInfo.board, version: 3, instructions_version: 3, instructions: "theirs" }, cursor: cursor(8) }),
    });
    const c = new BoardController(fake.rpc, "web", { self: "agt_h" });
    await c.load();
    expect(await saveInstructions(c, "mine", 1)).toEqual({ ok: false, version: 3, text: "theirs" });
    expect(fake.calls.some((x) => x.method === "update_board")).toBe(false);
    expect(c.store.board()?.instructions).toBe("theirs");
  });

  // With `board.instructions_edit` the save is one
  // guarded write, so an append landing after the editor read the board is
  // refused instead of overwritten.
  it("with board.instructions_edit, saves with if_instructions_version and no pre-read", async () => {
    const fake = fakeRpc({
      get_board_view: () => view(1),
      list_members: () => ({ items: [], cursor: cursor(5) }),
      update_board: (params) => ({ ...boardInfo, board: { ...boardInfo.board, version: 2, instructions_version: 2, instructions: params.instructions }, cursor: cursor(7), replayed: false }),
    });
    const c = new BoardController(fake.rpc, "web", { self: "agt_h" });
    await c.load();
    expect(await saveInstructions(c, "v2 text", 1, true)).toEqual({ ok: true, version: 2 });
    expect(fake.calls.filter((x) => x.method === "get_board")).toHaveLength(0);
    expect(fake.calls.find((x) => x.method === "update_board")?.params).toEqual({ board: boardId, instructions: "v2 text", if_instructions_version: 1 });
    expect(c.store.board()?.instructions_version).toBe(2);
  });

  it("with board.instructions_edit, an instructions_version_mismatch reads the newer text and reports a conflict", async () => {
    const fake = fakeRpc({
      get_board_view: () => view(1),
      list_members: () => ({ items: [], cursor: cursor(5) }),
      // An agent appended after the editor opened at version 1: the daemon refuses the stale save.
      update_board: async () => {
        throw { code: "conflict", message: "instructions mismatch", details: { reason: "instructions_version_mismatch", current_version: 2 }, retryable: false };
      },
      get_board: () => ({ ...boardInfo, board: { ...boardInfo.board, version: 2, instructions_version: 2, instructions: "v1\n\nAppended rule." }, cursor: cursor(8) }),
    });
    const c = new BoardController(fake.rpc, "web", { self: "agt_h" });
    await c.load();
    expect(await saveInstructions(c, "mine", 1, true)).toEqual({ ok: false, version: 2, text: "v1\n\nAppended rule." });
    expect(fake.calls.map((x) => x.method).filter((m) => m === "update_board" || m === "get_board")).toEqual(["update_board", "get_board"]);
    expect(c.store.board()?.instructions).toBe("v1\n\nAppended rule.");
  });

  it("sends a drop's message with the move, and none when it is blank", async () => {
    const fake = fakeRpc({
      get_board_view: () => view(1),
      list_members: () => ({ items: [], cursor: cursor(5) }),
      move_item: (params) => ({ item: card(Number(params.if_version) + 1, { status_id: String((params.to as { status: string }).status) }), created: false, cursor: cursor(9), replayed: false }),
    });
    const c = new BoardController(fake.rpc, "web", { self: "agt_h" });
    await c.load();
    await c.move(itemId, doing, "top", "Ready for review");
    await c.move(itemId, todo, "top", "   ");
    const moves = fake.calls.filter((x) => x.method === "move_item").map((x) => x.params);
    expect(moves[0]).toMatchObject({ item: itemId, to: { status: doing }, message: "Ready for review" });
    expect(moves[1]).not.toHaveProperty("message");
  });
});

// ---- Review fixes: data currency of the panel ---------------------------------

describe("ItemController: the description editor's base (finding 1)", () => {
  it("never pairs old text with the card's newer version: a stale text is re-pulled first", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(1, "old"), cursor: cursor(5) } : new Promise((resolve) => (answer = resolve))),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    // Another agent changed the description: the card is at version 2, the text not yet.
    c.applyEvent(event(6, "item_updated", { item: card(2), fields: ["description"] }));
    expect(c.store.card?.version).toBe(2);
    expect(c.store.description).toBe("old");
    expect(c.editBase()).toBeNull();
    const editing = c.beginEdit();
    await settle();
    answer({ item: detail(2, "theirs"), cursor: cursor(6) });
    expect(await editing).toEqual({ text: "theirs", version: 2, timeline: 0 });
  });

  it("bases the editor on the text's own version, so an older text conflicts instead of overwriting", async () => {
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(1, "old"), cursor: cursor(5) } : { item: detail(3, "theirs"), cursor: cursor(8) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: (params) => {
        // The daemon holds version 3 with "theirs".
        if (params.if_version !== 3) throw conflict("version_mismatch");
        return { item: card(4), created: false, cursor: cursor(9), replayed: false };
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    // A move bumped the card (text unchanged), then a description edit landed whose event is not here yet.
    c.applyEvent(event(6, "item_moved", { item: card(2, { status_id: doing }), from_status: todo }));
    const base = c.editBase();
    expect(base).toEqual({ text: "old", version: 1, timeline: 0 });
    expect(await c.saveDescription("mine", base!)).toEqual({ ok: false, conflict: true, reason: "changed" });
    expect(fake.calls.filter((x) => x.method === "update_item").map((x) => x.params.if_version)).toEqual([1]);
    expect(c.store.description).toBe("theirs");
    expect(c.editBase()).toEqual({ text: "theirs", version: 3, timeline: 0 });
  });

  it("returns null when a stale text cannot be re-pulled", async () => {
    const fake = fakeRpc({
      get_item: (_p, n) => {
        if (n === 1) return { item: detail(1, "old"), cursor: cursor(5) };
        throw new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    c.applyEvent(event(6, "item_updated", { item: card(2), fields: ["description"] }));
    expect(await c.beginEdit()).toBeNull();
  });
});

describe("ItemController: reload after a gap (findings 2-4)", () => {
  const reloadable = (second: () => unknown, comments?: (call: number) => Paged<Comment>, historyItems?: (call: number) => Paged<EventEnvelope>) =>
    fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(10, "ten", { comment_count: 1 }), cursor: cursor(50) } : second()),
      get_board: () => boardInfo,
      list_comments: (_p, n) => comments?.(n) ?? page([comment("cmt_a", 1)], 50),
      item_history: (_p, n) => historyItems?.(n) ?? page([event(1, "item_created", { item: card(1) })], 50),
    });

  it("adopts a reloaded item whatever its versions, drops old tokens and items, and reads the newest page again", async () => {
    const fake = reloadable(
      // A restored snapshot of the same store: older versions and seqs.
      () => ({ item: detail(3, "three", { comment_count: 2, status_id: doing }), cursor: cursor(20) }),
      (n) => (n === 1 ? page([comment("cmt_stale", 9), comment("cmt_a", 1)], 50, "old-c-tok") : page([comment("cmt_gap", 2), comment("cmt_a", 1)], 20)),
      (n) =>
        n === 1
          ? page([event(25, "item_moved", { item: card(9) }), event(1, "item_created", { item: card(1) })], 50, "old-h-tok")
          : page([event(15, "comment_added", { comment: comment("cmt_gap", 2) }), event(1, "item_created", { item: card(1) })], 20),
    );
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    expect(c.store.comments.next).toBe("old-c-tok");
    expect(c.store.history.next).toBe("old-h-tok");
    await c.load();
    await settle();
    expect(c.store.card?.version).toBe(3);
    expect(c.store.card?.status_id).toBe(doing);
    expect(c.store.description).toBe("three");
    expect(c.store.commentCount).toBe(2);
    // Old tokens and items dropped; reads the newest page again without `after`.
    expect(fake.calls.filter((x) => x.method === "list_comments").map((x) => [x.params.after, x.params.newest_first])).toEqual([[undefined, true], [undefined, true]]);
    expect(fake.calls.filter((x) => x.method === "item_history").map((x) => [x.params.after, x.params.newest_first])).toEqual([[undefined, true], [undefined, true]]);
    expect(c.store.comments.next).toBeUndefined();
    expect(c.store.history.next).toBeUndefined();
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a", "cmt_gap"]);
    expect(c.store.history.items.map((e) => e.seq)).toEqual([1, 15]);
    // Later events apply from the new timeline.
    c.applyEvent(event(21, "item_moved", { item: card(4, { status_id: todo }), from_status: doing }));
    expect(c.store.card?.status_id).toBe(todo);
  });

  it("re-pages even when a page request from before the reload is still in flight", async () => {
    let stuck: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: (_p, n) => (n === 1 ? new Promise((resolve) => (stuck = resolve)) : page([comment("cmt_new", 2)], 6)),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await c.load();
    await settle();
    expect(fake.calls.filter((x) => x.method === "list_comments")).toHaveLength(2);
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_new"]);
    // The old answer, arriving late, is dropped.
    stuck(page([comment("cmt_old", 1)], 5));
    await settle();
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_new"]);
  });

  it("holds events during a reload and applies them after it", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const fake = reloadable(() => new Promise((resolve) => (answer = resolve)));
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const reloading = c.load();
    await settle();
    c.applyEvent(event(31, "item_moved", { item: card(4, { status_id: doing }), from_status: todo }));
    expect(c.store.card?.status_id).toBe(todo);
    answer({ item: detail(3, "three"), cursor: cursor(30) });
    await reloading;
    expect(c.store.card?.version).toBe(4);
    expect(c.store.card?.status_id).toBe(doing);
  });

  it("marks the item deleted when the reload finds it gone (finding 4)", async () => {
    const fake = reloadable(() => {
      throw new ApiError({ code: "not_found", message: "no such item", retryable: false }, 404);
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    let notified = 0;
    c.store.subscribe(() => (notified += 1));
    await expect(c.load()).resolves.toBeUndefined();
    expect(c.store.deleted).toBe(true);
    expect(c.isDisposed).toBe(true);
    expect(notified).toBeGreaterThan(0);
  });

  it("a re-pull that finds the item gone marks it deleted too", async () => {
    const fake = reloadable(() => {
      throw new ApiError({ code: "not_found", message: "no such item", retryable: false }, 404);
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await c.repull();
    expect(c.store.deleted).toBe(true);
  });

  it("reports fresh adoption only to the load that adopted the snapshot", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const unavailable = new Error("temporarily unavailable");
    let reads = 0;
    const fresh = { item: detail(10, "ten"), cursor: cursor(50) };
    const fake = reloadable(() => {
      reads += 1;
      if (reads === 1) return new Promise((resolve) => (answer = resolve));
      if (reads === 2) throw unavailable;
      return fresh;
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { requiresGrant: true });
    await c.load();

    const older = c.load();
    await expect(c.load()).rejects.toBe(unavailable);
    answer(fresh);
    await expect(older).resolves.toBeUndefined();
    expect(c.store.description).toBe("ten");
    await expect(c.load()).resolves.toBe(true);
    c.dispose();
  });

  it("requires a fresh item read after its board becomes unavailable", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const busy = new Error("temporarily unavailable");
    const fresh = { item: detail(12, "current detail"), cursor: cursor(52) };
    let reads = 0;
    const fake = reloadable(() => {
      switch (++reads) {
        case 1: return new Promise((resolve) => (answer = resolve));
        case 2: throw busy;
        default: return fresh;
      }
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { requiresGrant: true });
    await c.load();

    const old = c.load();
    c.suspendForRevalidation();
    answer({ item: detail(11, "superseded detail"), cursor: cursor(51) });
    await expect(old).resolves.toBeUndefined();
    expect(c.store.description).toBe("ten");

    await expect(c.load()).rejects.toBe(busy);
    expect(c.loadError).toBe(busy);
    expect(c.isDisposed).toBe(false);
    await expect(c.addComment("draft", "comment")).rejects.toThrow("the item is closed");
    await expect(c.load()).resolves.toBe(true);
    expect(c.store.description).toBe("current detail");
    expect(c.loadError).toBeNull();
    await expect(c.repull()).resolves.toEqual(fresh.item);
    c.dispose();
  });

  it("clears the load error during recovery while item access still awaits revalidation", async () => {
    const busy = new Error("temporarily unavailable");
    const fresh = { item: detail(12, "current detail"), cursor: cursor(52) };
    let reads = 0;
    let answer = (_result: typeof fresh) => {};
    let recover = (_result: typeof fresh) => {};
    const fake = reloadable(() => {
      if (++reads === 1) throw busy;
      return new Promise<typeof fresh>((resolve) => {
        if (reads === 2) answer = resolve;
        else recover = resolve;
      });
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { requiresGrant: true });
    await c.load();
    c.suspendForRevalidation();
    await expect(c.load()).rejects.toBe(busy);
    const pending = c.load();
    for (let i = 0; i <= MAX_PENDING; i++) c.applyEvent(event(60 + i, "item_updated", {}));
    answer(fresh);
    await settle();
    expect(c.revalidating).toBe(true);
    expect.soft(c.loadError).toBeNull();
    recover(fresh);
    await pending;
    expect(c.revalidating).toBe(false);
    c.dispose();
  });

  it("publishes item access when a background recovery read succeeds", async () => {
    let rejectRead = (_error: Error) => {};
    const retry = vi.fn<(fn: () => void) => unknown>();
    let reads = 0;
    const fresh = { item: detail(12, "current detail"), cursor: cursor(52) };
    const fake = reloadable(() => ++reads === 1
      ? new Promise((_, reject) => { rejectRead = reject; })
      : fresh);
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { requiresGrant: true, setTimer: retry });
    await c.load();
    c.suspendForRevalidation();
    const observed: boolean[] = [];
    c.store.subscribe(() => observed.push(c.revalidating));
    const failed = c.load();
    for (let i = 0; i <= MAX_PENDING; i++) c.applyEvent(event(60 + i, "item_updated", {}));
    rejectRead(new Error("temporarily unavailable"));
    await expect(failed).rejects.toThrow("temporarily unavailable");
    expect(observed.at(-1)).toBe(true);
    retry.mock.lastCall?.[0]();
    await settle();
    expect(observed.at(-1)).toBe(false);
    expect(c.loadError).toBeNull();
    expect(c.store.description).toBe("current detail");
    c.dispose();
  });

  it.each(["reload", "re-pull"] as const)("blocks writes after a hosted %s returns not_found", async (read) => {
    const missing = new ApiError({ code: "not_found", message: "not found", retryable: false }, 404);
    const fake = reloadable(() => { throw missing; });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { requiresGrant: true });
    await c.load();

    if (read === "reload") await expect(c.load()).rejects.toBe(missing);
    else await expect(c.repull()).resolves.toBe(false);
    expect(c.loadError).toBe(missing);
    expect(c.store.deleted).toBe(false);
    expect(c.isDisposed).toBe(false);
    await expect(c.addComment("draft", "comment")).rejects.toThrow("the item is closed");
    await expect(c.setPriority("high", "priority", 10)).rejects.toThrow("the item is closed");
    expect(fake.calls.filter(({ method }) => method === "add_comment" || method === "update_item")).toEqual([]);
    c.dispose();
  });

  it.each([
    ["description", "reload"], ["description", "re-pull"],
    ["title", "reload"], ["title", "re-pull"],
  ] as const)("keeps the %s draft when a hosted %s fails during a version retry", async (field, read) => {
    const missing = new ApiError({ code: "not_found", message: "not found", retryable: false }, 404);
    let rejectRead = (_error: unknown): void => undefined;
    let rejectWrite = (_error: unknown): void => undefined;
    const fake = fakeRpc({
      get_item: (_params, n) => n === 2
        ? new Promise((_, reject) => (rejectRead = reject))
        : { item: detail(3, "before"), cursor: cursor(5) },
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: (_params, n) => n === 1
        ? new Promise((_, reject) => (rejectWrite = reject))
        : { item: card(4), cursor: cursor(6) },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { requiresGrant: true });
    await c.load();
    const draft = "my draft";
    const save = () => field === "title"
      ? c.saveTitle(draft, c.titleBase()!)
      : c.saveDescription(draft, c.editBase()!);

    const saving = save();
    const reloading = read === "reload" ? expect(c.load()).rejects.toBe(missing) : undefined;
    rejectWrite(conflict("version_mismatch"));
    await settle();
    expect(fake.calls.filter(({ method }) => method === "get_item")).toHaveLength(2);
    rejectRead(missing);
    await reloading;
    expect(await saving).toEqual({ ok: false, conflict: false, error: missing });
    const updates = () => fake.calls.filter(({ method }) => method === "update_item").map(({ params }) => params[field]);
    expect(updates()).toEqual([draft]);

    await c.load();
    expect(await save()).toEqual({ ok: true });
    expect(updates()).toEqual([draft, draft]);
    c.dispose();
  });

  it("keeps the old item and its events on a transient reload failure", async () => {
    const fake = reloadable(() => {
      throw new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await expect(c.load()).rejects.toMatchObject({ code: "unavailable" });
    expect(c.store.deleted).toBe(false);
    c.applyEvent(event(60, "item_moved", { item: card(11, { status_id: doing }), from_status: todo }));
    expect(c.store.card?.status_id).toBe(doing);
  });

  it("signals a replaced store, so the view mounts a fresh panel (finding 3)", async () => {
    const fake = reloadable(() => ({ item: detail(1, "restored"), cursor: cursor(5, "dbs_restored") }));
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    let notified = 0;
    c.store.subscribe(() => (notified += 1));
    await c.load();
    expect(c.replaced).toBe(true);
    expect(c.isDisposed).toBe(true);
    expect(notified).toBeGreaterThan(0);
    expect(c.store.description).toBe("ten");
  });
});

describe("ItemController: failed comment and history pages (finding 5)", () => {
  it("keeps the failure for a Retry instead of loading forever", async () => {
    const down = new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      get_board: () => boardInfo,
      list_comments: (_p, n) => {
        if (n === 1) throw down;
        return page([comment("cmt_a", 1)], 6);
      },
      item_history: (_p, n) => {
        if (n === 1) throw down;
        return page([event(1, "item_created", { item: card(1) })], 6);
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    expect(c.commentsFailed).toBe(down);
    expect(c.historyFailed).toBe(down);
    expect(c.commentsLoading).toBe(false);
    expect(c.store.comments.loaded).toBe(false);
    // Retry: neither call rejects, and success clears the failure.
    await expect(c.loadMoreComments()).resolves.toBeUndefined();
    await expect(c.loadMoreHistory()).resolves.toBeUndefined();
    expect(c.commentsFailed).toBeNull();
    expect(c.historyFailed).toBeNull();
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a"]);
    expect(c.store.history.items.map((e) => e.seq)).toEqual([1]);
  });
});

// ---- Review run 2: the reload path ------------------------------------------------

describe("ItemController: a reload that fails transiently (run 2, finding 1)", () => {
  it("keeps the lists complete and live, instead of restarting them without re-paging", async () => {
    const fake = fakeRpc({
      get_item: (_p, n) => {
        if (n === 1) return { item: detail(1, ""), cursor: cursor(5) };
        throw new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
      },
      get_board: () => boardInfo,
      list_comments: () => page([comment("cmt_a", 1)], 5),
      item_history: () => page([event(1, "item_created", { item: card(1) })], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    await expect(c.load()).rejects.toMatchObject({ code: "unavailable" });
    await settle();
    expect(c.store.comments.complete).toBe(true);
    expect(c.store.history.complete).toBe(true);
    // A live comment shows at once (it is not held for a page that never comes).
    c.applyEvent(event(6, "comment_added", { comment: comment("cmt_live", 2), comment_count: 2 }));
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a", "cmt_live"]);
    expect(c.store.history.items.map((e) => e.seq)).toEqual([1, 6]);
  });

  it("requests again a first page that the failed reload's epoch dropped (it pages or offers Retry)", async () => {
    let stuck: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: (_p, n) => {
        if (n === 1) return { item: detail(1, ""), cursor: cursor(5) };
        throw new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
      },
      get_board: () => boardInfo,
      list_comments: (_p, n) => (n === 1 ? new Promise((resolve) => (stuck = resolve)) : page([comment("cmt_a", 1)], 6)),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await expect(c.load()).rejects.toMatchObject({ code: "unavailable" });
    await settle();
    stuck(page([comment("cmt_old", 0)], 5));
    await settle();
    expect(fake.calls.filter((x) => x.method === "list_comments")).toHaveLength(2);
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a"]);
    expect(c.commentsLoading).toBe(false);
  });
});

describe("ItemController: an edit across a reload (run 2, finding 2)", () => {
  it("never sends a base from an older timeline: the user reviews the current text first", async () => {
    const fake = fakeRpc({
      // The restored timeline reuses version 3 for other text.
      get_item: (_p, n) => (n === 1 ? { item: detail(3, "before") , cursor: cursor(9) } : { item: detail(3, "restored"), cursor: cursor(4) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
      update_item: () => ({ item: card(4), created: false, cursor: cursor(10), replayed: false }),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const base = c.editBase()!;
    expect(base).toEqual({ text: "before", version: 3, timeline: 0 });
    await c.load();
    expect(c.timeline).toBe(1);
    expect(await c.saveDescription("mine", base)).toEqual({ ok: false, conflict: true, reason: "reloaded" });
    expect(fake.calls.some((x) => x.method === "update_item")).toBe(false);
    // Rebased on what the user now sees, the save goes through.
    const reviewed = c.rebaseEdit();
    expect(reviewed).toEqual({ text: "restored", version: 3, timeline: 1 });
    expect(await c.saveDescription("mine", reviewed)).toEqual({ ok: true });
    expect(fake.calls.filter((x) => x.method === "update_item").map((x) => x.params.if_version)).toEqual([3]);
  });
});

describe("ItemStore: a reload adopts a new timeline (run 2, finding 3)", () => {
  it("drops comments the restore removed, accepts a reused history seq, and forgets held live entries", async () => {
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(5, ""), cursor: cursor(9) } : { item: detail(2, ""), cursor: cursor(4) }),
      get_board: () => boardInfo,
      list_comments: (_p, n) => (n === 1 ? page([comment("cmt_a", 1), comment("cmt_b", 2)], 9, "more") : page([comment("cmt_a", 1)], 4)),
      item_history: (_p, n) =>
        n === 1
          ? page([event(1, "item_created", { item: card(1) }), event(5, "item_moved", { item: card(5), from_status: todo })], 9)
          : page([event(1, "item_created", { item: card(1) }), event(5, "comment_added", { comment: comment("cmt_a", 1) })], 4),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    // Held while comments are still paging (the list has a next page).
    c.applyEvent(event(10, "comment_added", { comment: comment("cmt_old_timeline", 3), comment_count: 3 }));
    await c.load();
    await settle();
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a"]);
    expect(c.store.comments.complete).toBe(true);
    expect(c.store.history.items.map((e) => [e.seq, e.kind])).toEqual([[1, "item_created"], [5, "comment_added"]]);
  });
});

describe("ItemController: writes answered after a reload (run 2, finding 4)", () => {
  const setup = () => {
    const held: Record<string, (value: unknown) => void> = {};
    const hold = (name: string) => new Promise((resolve) => (held[name] = resolve));
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(5, "five"), cursor: cursor(9) } : { item: detail(1, "one"), cursor: cursor(2) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 2),
      item_history: () => page([], 2),
      set_owner: () => hold("set_owner"),
      add_subscribers: () => hold("add_subscribers"),
      add_comment: () => hold("add_comment"),
      update_item: () => hold("update_item"),
    });
    return { fake, held };
  };

  it("does not apply an owner, subscriber, comment or links answer from before the reload", async () => {
    const { fake, held } = setup();
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const owner = c.setOwner("agt_b", undefined, c.store.card?.version ?? 0);
    const subscribers = c.addSubscribers(["agt_r"]);
    const commented = c.addComment("hi", "comment");
    const linked = c.addLink({ kind: "url", target: "https://example.com" });
    await settle();
    await c.load(); // A restored timeline: version 1.
    expect(c.store.card?.version).toBe(1);
    held.set_owner?.({ item: card(6, { owner: { id: "agt_b", name: "builder" } }), created: false, cursor: cursor(10), replayed: false });
    held.add_subscribers?.({ item: card(7, { subscriber_ids: ["agt_r"], subscriber_count: 1 }), created: false, cursor: cursor(11), replayed: false });
    held.add_comment?.({ comment: comment("cmt_mine", 9), comment_count: 9, cursor: cursor(12), replayed: false });
    held.update_item?.({ item: card(8), created: false, cursor: cursor(13), replayed: false });
    await Promise.all([owner, subscribers, commented, linked]);
    await settle();
    expect(c.store.card?.version).toBe(1);
    expect(c.store.card?.owner).toBeUndefined();
    expect(c.store.card?.subscriber_ids).toBeUndefined();
    expect(c.store.commentCount).toBe(0);
    expect(c.store.comments.items).toEqual([]);
    expect(c.store.description).toBe("one");
    // No re-pull for the stale links answer either (only the two loads read the item).
    expect(fake.calls.filter((x) => x.method === "get_item")).toHaveLength(2);
  });

  it("does not apply a description save answered after a reload", async () => {
    const { fake, held } = setup();
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const saving = c.saveDescription("mine", c.editBase()!);
    await settle();
    await c.load();
    held.update_item?.({ item: card(6), created: false, cursor: cursor(10), replayed: false });
    expect(await saving).toEqual({ ok: true });
    expect(c.store.card?.version).toBe(1);
    expect(c.store.description).toBe("one");
  });
});

describe("ItemController: status names (run 2, finding 5)", () => {
  const renamed = (name: string) => ({
    ...boardInfo,
    task_statuses: [{ ...boardInfo.task_statuses[0], name }, boardInfo.task_statuses[1]],
  });

  it("refreshes the names on a status event and on a reload, latest answer only", async () => {
    let names = ["Todo", "To do", "Ready"];
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      get_board: (_p, n) => renamed(names[Math.min(n - 1, names.length - 1)] ?? "?"),
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    expect(c.statusName(todo)).toBe("Todo");
    c.applyEvent(event(6, "status_updated", { status: { ...boardInfo.task_statuses[0], name: "To do" } }, { item: undefined }));
    await settle();
    expect(c.statusName(todo)).toBe("To do");
    await c.load();
    await settle();
    expect(c.statusName(todo)).toBe("Ready");
    names = [];
  });

  it("keeps only the latest names when answers arrive out of order", async () => {
    const answers: Array<(value: unknown) => void> = [];
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      get_board: () => new Promise((resolve) => answers.push(resolve)),
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    c.applyEvent(event(6, "status_created", { status: { ...boardInfo.task_statuses[0] } }, { item: undefined }));
    await settle();
    answers[1]?.(renamed("Newest"));
    await settle();
    answers[0]?.(renamed("Oldest"));
    await settle();
    expect(c.statusName(todo)).toBe("Newest");
  });
});

// ---- Review run 3: a reload's read in flight is its own state -----------------

describe("ItemController: while a reload is pending (run 3)", () => {
  /** A controller loaded once, with its reload's `get_item` held until `answer`. */
  const pendingReload = async (lists: { comments?: (n: number) => unknown; history?: (n: number) => unknown } = {}) => {
    let answer: (value: unknown) => void = () => undefined;
    let fail: (error: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: (_p, n) =>
        n === 1 ? { item: detail(3, "before"), cursor: cursor(9) } : new Promise((resolve, reject) => ((answer = resolve), (fail = reject))),
      get_board: () => boardInfo,
      list_comments: (params, n) => lists.comments?.(n) ?? (params.after === undefined ? page([comment("cmt_a", 1)], 9, "old-token") : page([comment("cmt_stale", 9)], 9)),
      item_history: (params, n) => lists.history?.(n) ?? (params.after === undefined ? page([event(1, "item_created", { item: card(1) })], 9, "old-token") : page([event(8, "item_moved", { item: card(3), from_status: todo })], 9)),
      update_item: () => ({ item: card(4), created: false, cursor: cursor(10), replayed: false }),
      set_owner: () => ({ item: card(4), created: false, cursor: cursor(10), replayed: false }),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    const reloading = c.load();
    await settle();
    return { c, fake, reloading, answer: (v: unknown) => answer(v), fail: (e: unknown) => fail(e) };
  };
  const count = (fake: { calls: Array<{ method: string }> }, method: string) => fake.calls.filter((x) => x.method === method).length;

  it("starts no page request (finding 1): the fresh first pages show after the reload", async () => {
    const { c, fake, reloading, answer } = await pendingReload();
    expect(c.reloading).toBe(true);
    // "Load older" or Retry while the read is in flight: nothing is sent.
    await c.loadOlder();
    await c.loadMoreComments();
    await c.loadMoreHistory();
    expect(count(fake, "list_comments")).toBe(1);
    expect(count(fake, "item_history")).toBe(1);
    answer({ item: detail(3, "restored"), cursor: cursor(4) });
    await reloading;
    await settle();
    expect(c.reloading).toBe(false);
    // The fresh first pages were requested from the start, not with the old timeline's token.
    expect(fake.calls.filter((x) => x.method === "list_comments").map((x) => x.params.after)).toEqual([undefined, undefined]);
    expect(fake.calls.filter((x) => x.method === "item_history").map((x) => x.params.after)).toEqual([undefined, undefined]);
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a"]);
    expect(c.store.history.items.map((e) => e.seq)).toEqual([1]);
  });

  it("drops a page started on the old timeline and still loads the fresh first page", async () => {
    let stale: (value: unknown) => void = () => undefined;
    let answer: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(3, ""), cursor: cursor(9) } : new Promise((resolve) => (answer = resolve))),
      get_board: () => boardInfo,
      list_comments: (params) => (params.after === "old-token" ? new Promise((resolve) => (stale = resolve)) : page([comment("cmt_a", 1)], 9, "old-token")),
      item_history: () => page([], 9),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    void c.loadMoreComments(); // Page 2 of the old timeline, in flight.
    await settle();
    const reloading = c.load();
    await settle();
    answer({ item: detail(3, ""), cursor: cursor(4) });
    await reloading;
    await settle();
    stale(page([comment("cmt_stale", 9)], 9));
    await settle();
    expect(fake.calls.filter((x) => x.method === "list_comments").map((x) => x.params.after)).toEqual([undefined, "old-token", undefined]);
    expect(c.store.comments.items.map((x) => x.id)).toEqual(["cmt_a"]);
  });

  it("holds a description save until the reload settles, then asks for review (finding 2)", async () => {
    const { c, fake, reloading, answer } = await pendingReload();
    const base = { text: "before", version: 3, timeline: 0 };
    const saving = c.saveDescription("mine", base);
    await settle();
    expect(count(fake, "update_item")).toBe(0);
    // The restore reuses version 3 for other text.
    answer({ item: detail(3, "restored"), cursor: cursor(4) });
    await reloading;
    expect(await saving).toEqual({ ok: false, conflict: true, reason: "reloaded" });
    expect(count(fake, "update_item")).toBe(0);
    expect(c.store.description).toBe("restored");
  });

  it("sends a held save once a reload fails (the old timeline stands)", async () => {
    const { c, fake, reloading, fail } = await pendingReload();
    const saving = c.saveDescription("mine", { text: "before", version: 3, timeline: 0 });
    await settle();
    expect(count(fake, "update_item")).toBe(0);
    fail(new ApiError({ code: "unavailable", message: "down", retryable: true }, 503));
    await expect(reloading).rejects.toMatchObject({ code: "unavailable" });
    expect(await saving).toEqual({ ok: true });
    expect(fake.calls.filter((x) => x.method === "update_item").map((x) => x.params.if_version)).toEqual([3]);
  });

  it("refuses other writes and skips re-pulls, then allows them after the reload", async () => {
    const { c, fake, reloading, answer } = await pendingReload();
    await expect(c.setOwner("agt_b", undefined, c.store.card?.version ?? 0)).rejects.toBeInstanceOf(ReloadPendingError);
    await expect(c.addComment("hi", "comment")).rejects.toMatchObject({ code: "reload_pending" });
    await expect(c.addLink({ kind: "url", target: "https://example.com" })).rejects.toMatchObject({ code: "reload_pending" });
    await c.repull();
    expect(count(fake, "set_owner")).toBe(0);
    expect(count(fake, "add_comment")).toBe(0);
    expect(count(fake, "update_item")).toBe(0);
    expect(count(fake, "get_item")).toBe(2);
    answer({ item: detail(3, "restored"), cursor: cursor(4) });
    await reloading;
    await c.setOwner("agt_b", undefined, c.store.card?.version ?? 0);
    expect(count(fake, "set_owner")).toBe(1);
  });

  it("ends the pending state when the reload finds the item gone or another store", async () => {
    const gone = await pendingReload();
    gone.fail(new ApiError({ code: "not_found", message: "gone", retryable: false }, 404));
    await gone.reloading;
    expect(gone.c.reloading).toBe(false);
    expect(gone.c.store.deleted).toBe(true);
    // A save held across it is released (and finds the item closed).
    const other = await pendingReload();
    const saving = other.c.saveDescription("mine", { text: "before", version: 3, timeline: 0 });
    other.answer({ item: detail(3, "x"), cursor: cursor(4, "dbs_other") });
    await other.reloading;
    expect(other.c.replaced).toBe(true);
    expect(other.c.reloading).toBe(false);
    expect(await saving).toMatchObject({ ok: false, conflict: false });
  });
});

// ---- Review run 4: overflow while a read is in flight; failed first loads -----

describe("ItemController: events overflowing a read in flight (run 4, finding 1)", () => {
  /** MAX_PENDING events about another item, then one renaming this item: the rename is beyond the buffer. */
  const flood = (c: ItemController, from: number): void => {
    for (let k = 0; k < MAX_PENDING; k += 1) {
      c.applyEvent(event(from + k, "item_moved", { item: { ...card(k + 1), id: "tsk_other" }, from_status: todo }, { item: "tsk_other" }));
    }
    c.applyEvent(event(from + MAX_PENDING, "item_updated", { item: card(2, { title: "Renamed during the read" }), fields: ["title"] }));
  };

  it("reads the item again instead of replaying a truncated buffer (first load)", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? new Promise((resolve) => (answer = resolve)) : { item: detail(2, "", { title: "Renamed during the read" }), cursor: cursor(5000) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 5000),
      item_history: () => page([], 5000),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    const loading = c.load();
    await settle();
    flood(c, 10);
    answer({ item: detail(1, ""), cursor: cursor(9) }); // A read from before the flood.
    await loading;
    await settle();
    expect(fake.calls.filter((x) => x.method === "get_item")).toHaveLength(2);
    expect(c.store.card?.title).toBe("Renamed during the read");
    expect(c.timeline).toBe(1);
    expect(c.reloading).toBe(false);
    // Lists were paged on the recovered timeline.
    expect(c.store.comments.complete).toBe(true);
    expect(c.store.history.complete).toBe(true);
  });

  it("recovers the same way when the overflow happens during a reload", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: (_p, n) =>
        n === 1
          ? { item: detail(1, ""), cursor: cursor(9) }
          : n === 2
            ? new Promise((resolve) => (answer = resolve))
            : { item: detail(2, "", { title: "Renamed during the read" }), cursor: cursor(5000) },
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    const reloading = c.load();
    await settle();
    flood(c, 10);
    answer({ item: detail(1, ""), cursor: cursor(9) });
    await reloading;
    await settle();
    expect(fake.calls.filter((x) => x.method === "get_item")).toHaveLength(3);
    expect(c.store.card?.title).toBe("Renamed during the read");
    expect(c.reloading).toBe(false);
  });

  it("after an overflow whose read failed, reads again with backoff until one succeeds", async () => {
    const timers: Array<{ fn: () => void; ms: number }> = [];
    let answer: (value: unknown) => void = () => undefined;
    let reject: (error: unknown) => void = () => undefined;
    const down = new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
    const fake = fakeRpc({
      get_item: (_p, n) => {
        if (n === 1) return { item: detail(1, ""), cursor: cursor(9) };
        if (n === 2) return new Promise((resolve, fail) => ((answer = resolve), (reject = fail)));
        if (n === 3) throw down;
        return { item: detail(2, "", { title: "Renamed during the read" }), cursor: cursor(5000) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { setTimer: (fn, ms) => timers.push({ fn, ms }), clearTimer: () => undefined });
    await c.load();
    const reloading = c.load();
    await settle();
    flood(c, 10);
    reject(down);
    await expect(reloading).rejects.toBe(down);
    void answer;
    // The truncated buffer was not replayed; a recovery read is scheduled.
    expect(c.store.card?.title).toBe("Task");
    expect(timers.map((t) => t.ms)).toEqual([1000]);
    timers.shift()?.fn(); // Fails again: the next attempt backs off.
    await settle();
    expect(timers.map((t) => t.ms)).toEqual([2000]);
    timers.shift()?.fn();
    await settle();
    expect(c.store.card?.title).toBe("Renamed during the read");
    expect(timers).toEqual([]);
    expect(fake.calls.filter((x) => x.method === "get_item")).toHaveLength(4);
  });
});

describe("ItemController: a failed first load (run 4, finding 2)", () => {
  it("announces the failure and clears it, announced, when a later load succeeds", async () => {
    const down = new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
    const fake = fakeRpc({
      get_item: (_p, n) => {
        if (n === 1) throw down;
        return { item: detail(1, "back"), cursor: cursor(5) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 5),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    const seen: unknown[] = [];
    c.store.subscribe(() => seen.push(c.loadError));
    await expect(c.load()).rejects.toBe(down);
    expect(c.loadError).toBe(down);
    expect(seen).toContain(down);
    // Retry (or a board reload) runs the load again.
    await c.load();
    expect(c.loadError).toBeNull();
    expect(seen[seen.length - 1]).toBeNull();
    expect(seen.indexOf(null)).toBeGreaterThan(seen.indexOf(down));
    expect(c.store.description).toBe("back");
  });
});

// ---- Review run 5: recovery obligations survive; held live entries are never evicted ----

describe("ItemController: the overflow recovery obligation (run 5, finding 1)", () => {
  it("keeps it when the recovering read fails, and retries with backoff until a read succeeds", async () => {
    const timers: Array<{ fn: () => void; ms: number }> = [];
    let answer: (value: unknown) => void = () => undefined;
    const down = new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
    const fake = fakeRpc({
      get_item: (_p, n) => {
        if (n === 1) return new Promise((resolve) => (answer = resolve));
        if (n === 2) throw down; // The recovering read (right after the overflowed one) fails.
        return { item: detail(2, "", { title: "Renamed during the read" }), cursor: cursor(5000) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { setTimer: (fn, ms) => timers.push({ fn, ms }), clearTimer: () => undefined });
    const loading = c.load();
    await settle();
    for (let k = 0; k < MAX_PENDING; k += 1) {
      c.applyEvent(event(10 + k, "item_moved", { item: { ...card(k + 1), id: "tsk_other" }, from_status: todo }, { item: "tsk_other" }));
    }
    c.applyEvent(event(10 + MAX_PENDING, "item_updated", { item: card(2, { title: "Renamed during the read" }), fields: ["title"] }));
    answer({ item: detail(1, ""), cursor: cursor(9) });
    await expect(loading).rejects.toBe(down);
    expect(c.store.card?.title).toBe("Task");
    // Still owed: a retry is scheduled.
    expect(timers.map((t) => t.ms)).toEqual([1000]);
    timers.shift()?.fn();
    await settle();
    expect(c.store.card?.title).toBe("Renamed during the read");
    expect(timers).toEqual([]);
    expect(fake.calls.filter((x) => x.method === "get_item")).toHaveLength(3);
  });

  it("is cleared only by a read that started after the overflow", async () => {
    const timers: Array<{ fn: () => void; ms: number }> = [];
    let answer: (value: unknown) => void = () => undefined;
    const down = new ApiError({ code: "unavailable", message: "down", retryable: true }, 503);
    const fake = fakeRpc({
      get_item: (_p, n) => {
        if (n === 1) return { item: detail(1, ""), cursor: cursor(9) };
        if (n === 2) return new Promise((_resolve, reject) => (answer = reject));
        if (n === 3) throw down;
        return { item: detail(2, "", { title: "Recovered" }), cursor: cursor(5000) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId, { setTimer: (fn, ms) => timers.push({ fn, ms }), clearTimer: () => undefined });
    await c.load();
    const reloading = c.load();
    await settle();
    for (let k = 0; k <= MAX_PENDING; k += 1) c.applyEvent(event(10 + k, "item_moved", { item: { ...card(k + 1), id: "tsk_other" }, from_status: todo }, { item: "tsk_other" }));
    answer(down);
    await expect(reloading).rejects.toBe(down);
    expect(timers.map((t) => t.ms)).toEqual([1000]);
    timers.shift()?.fn(); // Read 3 fails: the obligation stays and the next retry backs off.
    await settle();
    expect(timers.map((t) => t.ms)).toEqual([2000]);
    timers.shift()?.fn();
    await settle();
    expect(c.store.card?.title).toBe("Recovered");
    expect(timers).toEqual([]);
  });
});

describe("Paged lists never evict a held live entry", () => {
  it("reads the first page again with no token when held live comments overflow before it lands", async () => {
    let first: (value: unknown) => void = () => undefined;
    const all = Array.from({ length: MAX_EARLY + 1 }, (_, k) => comment(`cmt_${String(k).padStart(5, "0")}`, 10 + k));
    const fake = fakeRpc({
      get_item: () => ({ item: detail(1, ""), cursor: cursor(5) }),
      get_board: () => boardInfo,
      // The first page was read before the live comments existed; the re-read has them all.
      list_comments: (_p, n) => (n === 1 ? new Promise((resolve) => (first = resolve)) : page([...all].reverse(), 2000)),
      item_history: () => page([], 5),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    all.forEach((x, k) => c.applyEvent(event(6 + k, "comment_added", { comment: x, comment_count: k + 1 })));
    first(page([], 5, "stale-tok"));
    await settle();
    expect(fake.calls.filter((x) => x.method === "list_comments").map((x) => x.params.after)).toEqual([undefined, undefined]);
    expect(c.store.comments.complete).toBe(true);
    expect(c.store.comments.items).toHaveLength(MAX_EARLY + 1);
    expect(c.store.comments.items[0]?.id).toBe("cmt_00000");
  });

  it("discards a stale first page after overflow and asks for a fresh first page without a token", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    for (let k = 0; k <= MAX_EARLY; k += 1) s.applyEvent(event(100 + k, "comment_added", { comment: comment(`cmt_${k}`, k), comment_count: k + 1 }));
    // The stale first page predates the overflowed entries.
    s.applyHistoryPage(page([event(2, "item_moved", { item: card(2), from_status: todo })], 6, "stale-tok"));
    expect(s.history.loaded).toBe(false);
    expect(s.history.complete).toBe(false);
    expect(s.history.reread).toBe(true);
    expect(s.history.next).toBeUndefined();
    const fresh = [...Array.from({ length: MAX_EARLY + 1 }, (_, k) => event(100 + k, "comment_added", { comment: comment(`cmt_${k}`, k) })), event(2, "item_moved", { item: card(2), from_status: todo })].reverse();
    s.applyHistoryPage(page(fresh, 2000, "older-tok"));
    expect(s.history.loaded).toBe(true);
    expect(s.history.reread).toBe(false);
    expect(s.history.next).toBe("older-tok");
    expect(s.history.items.map((e) => e.seq)).toEqual([2, ...Array.from({ length: MAX_EARLY + 1 }, (_, k) => 100 + k)]);
  });

  it("keeps live entries arriving during the re-read and merges them once the fresh first page lands", () => {
    const s = new ItemStore();
    s.applyDetail(detail(1, ""), cursor(1));
    for (let k = 0; k <= MAX_EARLY; k += 1) s.applyEvent(event(100 + k, "comment_added", { comment: comment(`cmt_x${k}`, 100 + k), comment_count: k + 2 }));
    s.applyCommentsPage(page([comment("cmt_old", 1)], 6, "stale-tok"));
    expect(s.comments.reread).toBe(true);
    // Arrives while the re-read is in flight: held, then merged once the fresh first page lands.
    s.applyEvent(event(5000, "comment_added", { comment: comment("cmt_late", 9000), comment_count: 2000 }));
    const fresh = Array.from({ length: MAX_EARLY + 1 }, (_, k) => comment(`cmt_x${k}`, 100 + k));
    s.applyCommentsPage(page([...fresh].reverse(), 4999));
    expect(s.comments.complete).toBe(true);
    expect(s.comments.items.map((x) => x.id)).toEqual([...fresh.map((x) => x.id), "cmt_late"]);
  });
});

// ---- Pull-request references --------------------------------------------------

describe("ItemController: pull-request references", () => {
  const written = (version: number, refs?: string[]) => ({ item: card(version, refs ? { pull_requests: refs } : {}), created: false, cursor: cursor(20 + version), replayed: false });
  const loaded = async (updateItem: (params: Record<string, unknown>, n: number) => unknown, item = detail(3, "text", { pull_requests: ["acme/api#7"] })) => {
    let reads = 0;
    const fake = fakeRpc({
      get_item: () => {
        reads += 1;
        return reads === 1 ? { item, cursor: cursor(9) } : { item: detail(5, "text", { pull_requests: ["acme/api#7"] }), cursor: cursor(12) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
      update_item: updateItem,
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    return { c, fake, updates: () => fake.calls.filter((x) => x.method === "update_item").map((x) => x.params) };
  };

  it("adds the input as typed and removes the canonical reference, with the card's if_version", async () => {
    const { c, updates } = await loaded((params, n) => (n === 1 ? written(4, ["acme/api#7", "acme/api#12"]) : written(5, ["acme/api#12"])));
    await c.addPullRequest("https://github.com/Acme/API/pull/12/files");
    expect(c.store.card?.pull_requests).toEqual(["acme/api#7", "acme/api#12"]);
    await c.removePullRequest("acme/api#7");
    expect(c.store.card?.pull_requests).toEqual(["acme/api#12"]);
    expect(updates()).toEqual([
      { item: itemId, add_pull_requests: ["https://github.com/Acme/API/pull/12/files"], if_version: 3 },
      { item: itemId, remove_pull_requests: ["acme/api#7"], if_version: 4 },
    ]);
  });

  it("rejects with the daemon's invalid_request, changing nothing", async () => {
    const invalid = new ApiError({ code: "invalid_request", message: "pull_requests: expected owner/repo#number", retryable: false }, 400);
    const { c, updates } = await loaded(() => {
      throw invalid;
    });
    await expect(c.addPullRequest("not a ref")).rejects.toBe(invalid);
    expect(updates()).toHaveLength(1);
    expect(c.store.card?.pull_requests).toEqual(["acme/api#7"]);
  });

  it("retries once on a version conflict, on the re-pulled version", async () => {
    const { c, updates } = await loaded((_p, n) => {
      if (n === 1) throw conflict("version_mismatch");
      return written(6, ["acme/api#7", "acme/web#1"]);
    });
    await c.addPullRequest("acme/web#1");
    expect(updates().map((p) => p.if_version)).toEqual([3, 5]);
    expect(c.store.card?.pull_requests).toEqual(["acme/api#7", "acme/web#1"]);
  });

  it("a second conflict rejects; a removal whose reference is gone after the re-pull is done", async () => {
    const twice = await loaded(() => {
      throw conflict("version_mismatch");
    });
    await expect(twice.c.addPullRequest("acme/web#1")).rejects.toMatchObject({ code: "conflict" });
    expect(twice.updates()).toHaveLength(2);

    const gone = await loaded(() => {
      throw conflict("version_mismatch");
    }, detail(3, "text", { pull_requests: ["acme/api#7", "acme/web#2"] }));
    // The re-pull (version 5) no longer carries acme/web#2: nothing to retry.
    await gone.c.removePullRequest("acme/web#2");
    expect(gone.updates()).toHaveLength(1);
  });

  it("refuses while a reload is pending, and a live item_updated naming pull_requests updates the card", async () => {
    let answer: (value: unknown) => void = () => undefined;
    const fake = fakeRpc({
      get_item: (_p, n) => (n === 1 ? { item: detail(3, "text"), cursor: cursor(9) } : new Promise((resolve) => (answer = resolve))),
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
      update_item: () => written(4, ["acme/api#1"]),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    c.applyEvent(event(10, "item_updated", { item: card(4, { pull_requests: ["acme/api#9"] }), fields: ["pull_requests"] }));
    expect(c.store.card?.pull_requests).toEqual(["acme/api#9"]);
    // Not a text change: no re-pull.
    expect(c.store.textStale).toBe(false);
    const reloading = c.load();
    await settle();
    await expect(c.addPullRequest("acme/api#1")).rejects.toBeInstanceOf(ReloadPendingError);
    await expect(c.removePullRequest("acme/api#9")).rejects.toMatchObject({ code: "reload_pending" });
    expect(fake.calls.filter((x) => x.method === "update_item")).toHaveLength(0);
    answer({ item: detail(4, "text", { pull_requests: ["acme/api#9"] }), cursor: cursor(11) });
    await reloading;
  });

  it("a write answered after a reload does not overwrite the reloaded card", async () => {
    let finish: (value: unknown) => void = () => undefined;
    let reads = 0;
    const fake = fakeRpc({
      get_item: () => {
        reads += 1;
        return reads === 1 ? { item: detail(3, "text"), cursor: cursor(9) } : { item: detail(2, "restored"), cursor: cursor(4) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
      update_item: () => new Promise((resolve) => (finish = resolve)),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();
    await settle();
    const adding = c.addPullRequest("acme/api#1");
    await settle();
    await c.load();
    finish(written(9, ["acme/api#1"]));
    await adding;
    expect(c.store.card?.version).toBe(2);
    expect(c.store.card?.pull_requests).toBeUndefined();
  });
});

// Review run 2 on PR #21: a dependency's event during the read that lists it is not lost.
describe("ItemController: dependency events during the read that lists them", () => {
  const dep = (title: string) => ({ id: "tsk_2", number: 2, title, status_id: todo, done: false });
  const depEvent = (seq: number, title: string, id = "tsk_2", number = 2) => event(seq, "item_updated", { item: { ...card(8), id, number, title }, fields: ["title"] }, { item: id });
  /** get_item answers in order; each entry is an answer or a gate the test opens with the answer. */
  const setup = () => {
    const gates: Array<(value: unknown) => void> = [];
    const answers: unknown[] = [];
    const fake = fakeRpc({
      get_item: () => {
        if (answers.length === 0) return new Promise((resolve) => gates.push(resolve));
        const answer = answers.shift();
        if (answer instanceof Error) throw answer;
        return answer;
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 9),
      item_history: () => page([], 9),
      update_item: () => ({ item: card(4, { dep_count: 1, open_deps: 1 }), created: false, cursor: cursor(14), replayed: false }),
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    const reads = () => fake.calls.filter((x) => x.method === "get_item").length;
    const read = (version: number, seq: number, title?: string) => ({ item: detail(version, "text", title === undefined ? {} : { dependencies: [dep(title)], dep_count: 1, open_deps: 1 }), cursor: cursor(seq) });
    return { c, reads, read, answers, open: (value: unknown) => (gates.shift() as (v: unknown) => void)(value) };
  };

  it("an empty list, a dependency added, renamed while the read is pending: a follow-up read makes the row fresh", async () => {
    const t = setup();
    t.answers.push(t.read(3, 9));
    await t.c.load();
    await settle();
    expect(t.c.store.dependencies).toEqual([]);
    const adding = t.c.addDependency("web#2");
    await settle();
    expect(t.reads()).toBe(2);
    // The rename lands while the read is in flight; that read answers from before it.
    t.c.applyEvent(depEvent(20, "Dep renamed"));
    t.answers.push(t.read(4, 22, "Dep renamed"));
    t.open(t.read(4, 15, "Dep"));
    await adding;
    await settle();
    expect(t.reads()).toBe(3);
    expect(t.c.store.dependencies.map((d) => d.title)).toEqual(["Dep renamed"]);
  });

  it("an unrelated item's event during the read causes no follow-up", async () => {
    const t = setup();
    t.answers.push(t.read(3, 9));
    await t.c.load();
    await settle();
    const adding = t.c.addDependency("web#2");
    await settle();
    t.c.applyEvent(depEvent(20, "Other", "tsk_9", 9));
    t.open(t.read(4, 21, "Dep"));
    await adding;
    await settle();
    expect(t.reads()).toBe(2);
    expect(t.c.store.dependencies.map((d) => d.title)).toEqual(["Dep"]);
  });
});

describe("ItemStore: task relations reconcile by seq (phase 16)", () => {
  const rel = (id: string, number: number, title = `T${number}`, board_id = boardId) => ({ id, board_id, number, title });
  const C = rel("tsk_c", 7, "Canonical");
  const D = rel("tsk_d", 3, "Other canonical", "brd_other");
  const X = rel("tsk_x", 9, "Related");
  const Y = rel("tsk_y", 10, "Also related");
  const withRelations = (version: number, relations: ItemDetail["relations"]): ItemDetail => detail(version, "", { relations });
  const lists = (s: ItemStore) => ({ of: s.relations.duplicateOf?.id, duplicates: s.relations.duplicates.map((i) => i.id), related: s.relations.related.map((i) => i.id) });

  it("a stale read completing after a reopening never restores the cleared relation", () => {
    const s = new ItemStore();
    s.applyDetail(withRelations(3, { duplicate_of: C }), cursor(10));
    expect(lists(s).of).toBe("tsk_c");
    // Reopened: the move carries the removed relation (ItemChange::Relations).
    s.applyEvent(event(12, "item_moved", { item: card(4), from_status: doing, changes: [{ field: "relations", removed: [{ kind: "duplicates", item: C }] }] }));
    expect(lists(s).of).toBeUndefined();
    // A read sent before the reopening answers late (its cursor, and its version, are older).
    s.applyDetail(withRelations(3, { duplicate_of: C }), cursor(11));
    expect(lists(s).of).toBeUndefined();
    // A read at the reopening's seq or later applies.
    s.applyDetail(withRelations(5, { duplicate_of: D }), cursor(14));
    expect(lists(s).of).toBe("tsk_d");
  });

  it("relations_changed patches the lists; an event no newer than the read (replayed on it) changes nothing", () => {
    const s = new ItemStore();
    s.applyDetail(withRelations(1, { related: [X] }), cursor(20));
    // Related at 18 and unrelated at 19: the read at 20 has neither; a held event replayed on it is ignored.
    s.applyEvent(event(18, "relations_changed", { item_id: itemId, added: [{ kind: "related", item: Y }], reason: "related" }));
    expect(lists(s).related).toEqual(["tsk_x"]);
    s.applyEvent(event(21, "relations_changed", { item_id: itemId, added: [{ kind: "related", item: Y }], reason: "related" }));
    s.applyEvent(event(22, "relations_changed", { item_id: itemId, added: [{ kind: "duplicated_by", item: rel("tsk_12", 12) }], reason: "marked" }));
    expect(lists(s)).toEqual({ of: undefined, duplicates: ["tsk_12"], related: ["tsk_x", "tsk_y"] });
    s.applyEvent(event(23, "relations_changed", { item_id: itemId, removed: [{ kind: "related", item: X }, { kind: "duplicated_by", item: rel("tsk_12", 12) }], reason: "unrelated" }));
    expect(lists(s)).toEqual({ of: undefined, duplicates: [], related: ["tsk_y"] });
    // A delayed read from between them restores neither.
    s.applyDetail(withRelations(1, { related: [X, Y], duplicates: [rel("tsk_12", 12)] }), cursor(22));
    expect(lists(s)).toEqual({ of: undefined, duplicates: [], related: ["tsk_y"] });
  });

  it("an accepted write's answer: an older read never restores what it removed, earlier events about other relations still apply", () => {
    const s = new ItemStore();
    s.applyDetail(withRelations(1, { related: [X] }), cursor(10));
    // unrelate_items answered at 15, before its event arrives.
    s.applyWrittenRelations({ removed: [{ kind: "related", item: X }] }, 15);
    expect(lists(s).related).toEqual([]);
    // An earlier event about another relation still applies; one re-adding X from before the answer does not.
    s.applyEvent(event(13, "relations_changed", { item_id: itemId, added: [{ kind: "related", item: X }, { kind: "related", item: Y }], reason: "related" }));
    expect(lists(s).related).toEqual(["tsk_y"]);
    // A read from before the answer is not adopted.
    s.applyDetail(withRelations(1, { related: [X, Y] }), cursor(14));
    expect(lists(s).related).toEqual(["tsk_y"]);
    // The write's own event (seq 15) changes nothing more; a read after it is adopted.
    s.applyEvent(event(15, "relations_changed", { item_id: itemId, removed: [{ kind: "related", item: X }], reason: "unrelated" }));
    s.applyDetail(withRelations(1, { related: [Y] }), cursor(16));
    expect(lists(s).related).toEqual(["tsk_y"]);
  });

  it("a mark reply at seq 12 arriving after a seq-15 read that shows the relation cleared leaves it cleared; newer replies still apply", () => {
    const s = new ItemStore();
    s.applyDetail(withRelations(3, {}), cursor(10));
    // Marked at 12 (its reply delayed), reopened at 14; a read at 15 shows the relation cleared and is adopted.
    s.applyDetail(withRelations(5, { related: [X] }), cursor(15));
    expect(lists(s)).toEqual({ of: undefined, duplicates: [], related: ["tsk_x"] });
    // The delayed reply: its card is older by version, and its relation patch is no newer than the adopted read.
    s.applyWritten(card(4, { duplicate_of: { id: C.id, board_id: C.board_id, number: C.number } }));
    s.applyMarked(C, 12);
    expect(lists(s)).toEqual({ of: undefined, duplicates: [], related: ["tsk_x"] });
    expect(s.card?.duplicate_of).toBeUndefined();
    // A reply at the read's own seq is in the read already; one after it still applies, relation by relation.
    s.applyWrittenRelations({ removed: [{ kind: "related", item: X }] }, 15);
    expect(lists(s).related).toEqual(["tsk_x"]);
    s.applyWrittenRelations({ removed: [{ kind: "related", item: X }] }, 16);
    s.applyEvent(event(16, "relations_changed", { item_id: itemId, added: [{ kind: "related", item: Y }], reason: "related" }));
    expect(lists(s).related).toEqual(["tsk_y"]);
  });

  it("a cleared_relation (a drag that reopened the duplicate) clears the canonical; an older read does not restore it", () => {
    const s = new ItemStore();
    s.applyDetail(withRelations(3, { duplicate_of: C, related: [X] }), cursor(10));
    s.applyClearedRelation({ canonical: C, repointed: [] }, 12);
    expect(lists(s)).toEqual({ of: undefined, duplicates: [], related: ["tsk_x"] });
    s.applyDetail(withRelations(3, { duplicate_of: C, related: [X] }), cursor(11));
    expect(lists(s).of).toBeUndefined();
  });

  it("a re-point replaces the canonical in one event; the card follows by version", () => {
    const s = new ItemStore();
    s.applyDetail(withRelations(3, { duplicate_of: C }), cursor(10));
    s.applyEvent(event(11, "relations_changed", {
      item_id: itemId,
      item: card(4, { duplicate_of: { id: D.id, board_id: D.board_id, number: D.number } }),
      added: [{ kind: "duplicates", item: D }],
      removed: [{ kind: "duplicates", item: C }],
      reason: "repointed",
      derived: true,
    }));
    expect(lists(s).of).toBe("tsk_d");
    expect(s.card?.duplicate_of?.id).toBe("tsk_d");
    expect(s.relations.duplicateOf?.board_id).toBe("brd_other");
  });

  it("a reset reloads: the reload's read is adopted whatever its seq, and the marks start over", () => {
    const s = new ItemStore();
    s.applyDetail(withRelations(3, { related: [X] }), cursor(40));
    s.applyEvent(event(50, "relations_changed", { item_id: itemId, removed: [{ kind: "related", item: X }], reason: "unrelated" }));
    // A restored snapshot: older seqs, other relations.
    s.adoptReload(withRelations(2, { duplicate_of: C, related: [X] }), cursor(5));
    expect(lists(s)).toEqual({ of: "tsk_c", duplicates: [], related: ["tsk_x"] });
    s.applyEvent(event(6, "relations_changed", { item_id: itemId, added: [{ kind: "related", item: Y }], reason: "related" }));
    expect(lists(s).related).toEqual(["tsk_x", "tsk_y"]);
  });

  it("mark_duplicate's answer applies the card and the relation (its own duplicates re-pointed away), guarded by the owner shown", async () => {
    const canonicalCard: ItemCard = { ...card(2), id: "tsk_c", number: 7, title: "Canonical", status_category: "active" };
    const owner = { id: "agt_b", name: "builder" };
    const fake = fakeRpc({
      get_item: () => ({ item: withRelations(3, { duplicates: [rel("tsk_5", 5)] }), cursor: cursor(10) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 10),
      item_history: () => page([], 10),
      mark_duplicate: () => ({ item: card(4, { duplicate_of: { id: "tsk_c", board_id: boardId, number: 7 } }), canonical: canonicalCard, cursor: cursor(14), replayed: false }),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    await settle();
    await controller.markDuplicate("web#7", { repointDeps: true, ifOwner: owner });
    expect(fake.calls.find((c) => c.method === "mark_duplicate")?.params).toEqual({ item: itemId, of: "web#7", repoint_deps: true, if_owner: owner });
    expect(controller.store.card?.duplicate_of?.id).toBe("tsk_c");
    expect(controller.store.relations.duplicateOf).toEqual({ id: "tsk_c", board_id: boardId, number: 7, title: "Canonical", status_category: "active" });
    expect(controller.store.relations.duplicates).toEqual([]);
    // A read sent before the mark answers late: nothing comes back.
    controller.store.applyDetail(withRelations(3, { duplicates: [rel("tsk_5", 5)] }), cursor(12));
    expect(controller.store.relations.duplicates).toEqual([]);
    expect(controller.store.relations.duplicateOf?.id).toBe("tsk_c");
  });

  it("relatedItem follows live stream events and ignores an older lookup response", async () => {
    const parentId = "tsk_parent";
    const done = "sts_done";
    let releaseLookup!: (value: { item: ItemDetail; cursor: Cursor }) => void;
    let parentLookups = 0;
    const fake = fakeRpc({
      get_item: (params) => {
        if (params.item === parentId) {
          parentLookups += 1;
          if (parentLookups === 1) return new Promise((resolve) => { releaseLookup = resolve; });
          return { item: detail(5, "", { id: parentId, number: 1, title: "Parent after reload", status_id: done, status_category: "done" }), cursor: cursor(30) };
        }
        return { item: detail(1, "", { parent_id: parentId }), cursor: cursor(10) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 10),
      item_history: () => page([], 10),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    await settle();
    expect(controller.relatedItem(parentId)).toBeUndefined();
    // A newer board-stream move arrives while the first lookup is still in flight.
    controller.applyEvent(event(12, "item_moved", {
      item: card(3, { id: parentId, number: 1, title: "Parent", status_id: done, status_category: "done" }),
    }, { item: parentId }));
    expect(controller.relatedItem(parentId)).toMatchObject({ board_id: boardId, number: 1, title: "Parent", status_id: done, status_category: "done" });
    // The earlier lookup answers with an older version and status: it must not overwrite the live state.
    releaseLookup({ item: detail(2, "", { id: parentId, number: 1, title: "Parent", status_id: todo, status_category: "queued" }), cursor: cursor(11) });
    await settle();
    expect(controller.relatedItem(parentId)?.status_id).toBe(done);
    expect(controller.relatedItem(parentId)?.status_category).toBe("done");
    // A live rename without status_category keeps the held category for the same status.
    controller.applyEvent(event(13, "item_updated", {
      item: card(4, { id: parentId, number: 1, title: "Parent renamed", status_id: done }),
    }, { item: parentId }));
    expect(controller.relatedItem(parentId)).toMatchObject({ board_id: boardId, number: 1, title: "Parent renamed", status_id: done, status_category: "done" });
    // A reload adopts a new timeline and reads the parent again.
    await controller.load();
    expect(controller.relatedItem(parentId)).toBeUndefined();
    await settle();
    expect(controller.relatedItem(parentId)?.title).toBe("Parent after reload");
  });

  it("re-reads a reattached parent after a transient failure and discards the old lookup", async () => {
    const parentId = "tsk_parent";
    const parent = (title: string, version: number) =>
      ({ item: detail(version, "", { id: parentId, title }), cursor: cursor(20 + version) });
    let resolveOld!: (result: ReturnType<typeof parent>) => void;
    let reads = 0;
    const fake = fakeRpc({
      get_item: ({ item }) => {
        if (item !== parentId) return { item: detail(1, "", { parent_id: parentId }), cursor: cursor(10) };
        if (++reads === 1) return new Promise((resolve) => { resolveOld = resolve; });
        if (reads === 2) throw new ApiError({ code: "unavailable", message: "Connection lost", retryable: true }, 503);
        return parent("Current parent", 5);
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 10),
      item_history: () => page([], 10),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    expect(controller.relatedItem(parentId)).toBeUndefined();
    controller.applyEvent(event(12, "item_updated", { item: card(2) }));
    controller.applyEvent(event(13, "item_updated", { item: card(3, { parent_id: parentId }) }));
    expect(controller.relatedItem(parentId)).toBeUndefined();
    await settle();
    expect(reads).toBe(2);
    expect(controller.relatedItem(parentId)).toBeNull();
    expect(controller.relatedItem(parentId, 1)).toBeUndefined();
    await settle();
    expect(controller.relatedItem(parentId)?.title).toBe("Current parent");
    resolveOld(parent("Prior lookup", 6));
    await settle();
    expect(controller.relatedItem(parentId)?.title).toBe("Current parent");
  });

  it.each([["not_found", 404], ["forbidden", 403]] as const)("keeps a %s related lookup cached after reconnect", async (code, status) => {
    const parentId = "tsk_parent";
    const fake = fakeRpc({
      get_item: ({ item }) => {
        if (item === parentId) throw new ApiError({ code, message: "Unavailable", retryable: false }, status);
        return { item: detail(1, "", { parent_id: parentId }), cursor: cursor(10) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 10),
      item_history: () => page([], 10),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    expect(controller.relatedItem(parentId)).toBeUndefined();
    await settle();
    controller.store.touch();
    expect(controller.relatedItem(parentId)).toBeNull();
    expect(controller.relatedItem(parentId, 1)).toBeNull();
    expect(fake.calls.filter(({ params }) => params.item === parentId)).toHaveLength(1);
  });

  it("retains the event value if a pending related lookup fails", async () => {
    const parentId = "tsk_parent";
    let failLookup!: (error: Error) => void;
    const fake = fakeRpc({
      get_item: ({ item }) => item === parentId
        ? new Promise((_resolve, reject) => { failLookup = reject; })
        : { item: detail(1, "", { parent_id: parentId }), cursor: cursor(10) },
      get_board: () => boardInfo,
      list_comments: () => page([], 10),
      item_history: () => page([], 10),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    expect(controller.relatedItem(parentId)).toBeUndefined();
    controller.applyEvent(event(12, "item_updated", {
      item: card(3, { id: parentId, title: "Latest parent" }),
    }, { item: parentId }));
    failLookup(new Error("Connection lost"));
    await settle();
    expect(controller.relatedItem(parentId, 1)?.title).toBe("Latest parent");
    expect(fake.calls.filter(({ params }) => params.item === parentId)).toHaveLength(1);
  });

  it("restarts pending parent and project lookups when a reload fails", async () => {
    const pending = ["tsk_parent", "prj_project"];
    const releases = new Map<string, (value: { item: ItemDetail; cursor: Cursor }) => void>();
    let failReload = false;
    const result = (id: string, title: string, seq: number) => ({ item: detail(seq, "", { id, title }), cursor: cursor(seq) });
    const fake = fakeRpc({
      get_item: ({ item }) => {
        const id = String(item);
        if (pending.includes(id)) {
          if (!releases.has(id)) return new Promise((resolve) => releases.set(id, resolve));
          return result(id, "Fresh reference", 20);
        }
        if (failReload) throw new Error("Refresh failed");
        return { item: detail(1, "", { parent_id: pending[0], project_id: pending[1] }), cursor: cursor(10) };
      },
      get_board: () => boardInfo,
      list_comments: () => page([], 10),
      item_history: () => page([], 10),
    });
    const controller = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await controller.load();
    for (const id of pending) expect(controller.relatedItem(id)).toBeUndefined();
    failReload = true;
    await expect(controller.load()).rejects.toThrow("Refresh failed");
    for (const id of pending) {
      expect(controller.relatedItem(id)).toBeUndefined();
      releases.get(id)?.(result(id, "Stale reference", 30));
    }
    await settle();
    for (const id of pending) expect(controller.relatedItem(id)?.title).toBe("Fresh reference");
  });
});

describe("ItemStore milestone reconciliation", () => {
  const projectId = "prj_1";
  const m1 = "mst_1";
  const m2 = "mst_2";

  it("reconciles milestone renames, deletes and item updates by seq", () => {
    const s = new ItemStore();
    s.applyDetail(detail(2, "desc", { project_id: projectId, milestone: { id: m1, name: "Alpha" } }), cursor(10));
    s.applyHistoryPage(page([], 10));

    s.applyEvent(event(9, "project_milestone_renamed", {
      project_id: projectId,
      milestone: { id: m1, project_id: projectId, name: "Stale", position: 0 },
    }, { item: projectId }));
    expect(s.card?.milestone).toEqual({ id: m1, name: "Alpha" });

    s.applyEvent(event(12, "project_milestone_renamed", {
      project_id: projectId,
      milestone: { id: m1, project_id: projectId, name: "Alpha 2", position: 0 },
    }, { item: projectId }));
    expect(s.card?.milestone).toEqual({ id: m1, name: "Alpha 2" });
    expect(s.history.items).toHaveLength(0);

    s.applyEvent(event(11, "item_updated", {
      item: card(3, { project_id: projectId, milestone: { id: m1, name: "Alpha" } }),
      fields: ["title"],
    }));
    expect(s.card?.milestone).toEqual({ id: m1, name: "Alpha 2" });

    s.applyWritten(card(4, { project_id: projectId, milestone: { id: m1, name: "Alpha 3" } }));
    expect(s.card?.milestone).toEqual({ id: m1, name: "Alpha 3" });

    s.applyEvent(event(15, "project_milestone_deleted", {
      project_id: projectId,
      milestone_id: m1,
    }, { item: projectId }));
    expect(s.card?.milestone).toBeUndefined();
    expect(s.history.items).toHaveLength(1);

    s.applyDetail(detail(5, "desc", { project_id: projectId, milestone: { id: m1, name: "Alpha 3" } }), cursor(14));
    expect(s.card?.milestone).toBeUndefined();

    s.applyWritten(card(6, { project_id: projectId, milestone: { id: m1, name: "Alpha 3" } }));
    expect(s.card?.milestone).toBeUndefined();

    s.applyEvent(event(16, "item_updated", {
      item: card(7, { project_id: projectId, milestone: { id: m2, name: "Beta" } }),
      fields: ["milestone_id"],
    }));
    expect(s.card?.milestone).toEqual({ id: m2, name: "Beta" });

    const beforeCatalog = s.history.items.length;
    s.applyEvent(event(17, "project_milestone_created", {
      project_id: projectId,
      milestone: { id: "mst_3", project_id: projectId, name: "Gamma", position: 1 },
    }, { item: projectId }));
    s.applyEvent(event(18, "project_milestones_reordered", {
      project_id: projectId,
      order: ["mst_3", m2],
    }, { item: projectId }));
    expect(s.history.items).toHaveLength(beforeCatalog);
    expect(s.card?.milestone).toEqual({ id: m2, name: "Beta" });
  });

  it("orders setMilestone write answers against milestone rename events by cursor seq", async () => {
    let call = 0;
    const fake = fakeRpc({
      get_item: () => ({ item: detail(2, "desc", { project_id: projectId }), cursor: cursor(10) }),
      get_board: () => boardInfo,
      list_comments: () => page([], 10),
      item_history: () => page([], 10),
      set_task_milestone: () => {
        call += 1;
        if (call === 1) {
          return { item: card(3, { project_id: projectId, milestone: { id: m1, name: "Beta" } }), created: false, cursor: cursor(15), replayed: false };
        }
        return { item: card(4, { project_id: projectId, milestone: { id: m1, name: "Beta" } }), created: false, cursor: cursor(17), replayed: false };
      },
    });
    const c = new ItemController(fake.rpc, `${boardId}#4`, boardId);
    await c.load();

    await c.setMilestone(m1, projectId, "key-1", 2);
    expect(c.store.card?.milestone).toEqual({ id: m1, name: "Beta" });

    c.applyEvent(event(12, "project_milestone_renamed", {
      project_id: projectId,
      milestone: { id: m1, project_id: projectId, name: "Alpha", position: 0 },
    }, { item: projectId }));
    expect(c.store.card?.milestone).toEqual({ id: m1, name: "Beta" });

    c.applyEvent(event(18, "project_milestone_renamed", {
      project_id: projectId,
      milestone: { id: m1, project_id: projectId, name: "Gamma", position: 0 },
    }, { item: projectId }));
    expect(c.store.card?.milestone).toEqual({ id: m1, name: "Gamma" });

    await c.setMilestone(m1, projectId, "key-2", 3);
    expect(c.store.card?.milestone).toEqual({ id: m1, name: "Gamma" });
  });
});
