import { createRoot } from "solid-js";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { setAccessEndView, setHostedRpc } from "../accessEnd";
import { ApiClient, ApiError } from "../api/client";
import { EventStream, type StreamOptions } from "../api/sse";
import type { InboxEventEnvelope, Rpc } from "../api/types";
import { moveBoards } from "../moveBoard";
import { allBoards } from "./BoardPicker";
import { createInbox } from "./Inbox";
import { searchItems } from "./itemSearch";
import { favoritePanel } from "./UnifiedView";

vi.mock("solid-js/web", async (importOriginal) => ({
  ...await importOriginal<typeof import("solid-js/web")>(),
  delegateEvents: vi.fn(),
}));
vi.mock("../api/sse", () => ({ EventStream: vi.fn(class { close() {} }) }));

const closePage = vi.fn();
const disposers: (() => void)[] = [];
const cursor = (seq: number) => `dbs_test.${seq}.tag`;
const pageAt = (seq: number) => ({ items: [], cursor: cursor(seq), next: "next" });
const missing = () => new ApiError({ code: "not_found", message: "Board not found", retryable: false }, 404);
const pendingRead = (signal: AbortSignal) => new Promise((_, reject) => {
  signal.addEventListener("abort", () => reject(signal.reason));
});
function overflow(seq: number) {
  const [options] = vi.mocked(EventStream).mock.calls.at(-1)! as unknown as [StreamOptions<InboxEventEnvelope>];
  options.handlers.event({
    cursor: cursor(seq), seq, at: 1, kind: "message_received",
    data: { message: { id: crypto.randomUUID(), created_at: 1, topic: "overflow" } },
  });
}
const flush = async () => {
  await vi.advanceTimersByTimeAsync(0);
  await vi.dynamicImportSettled();
};

function mount(rpc: ApiClient["rpc"], accessSignals = true) {
  vi.stubGlobal("fetch", vi.fn(async (_url: string, init?: RequestInit) => {
    const { method, params } = JSON.parse(String(init?.body)) as { method: Parameters<Rpc>[0]; params: Parameters<Rpc>[1] };
    try {
      const result = await rpc(method, params as never, init?.signal ?? undefined);
      return new Response(JSON.stringify({ ok: true, result }), { status: 200 });
    } catch (error) {
      if (error instanceof ApiError) {
        return new Response(JSON.stringify({ ok: false, error: { code: error.code, message: error.message, retryable: error.retryable } }), { status: error.status });
      }
      throw error;
    }
  }));
  const client = new ApiClient("bat_test");
  client.manifest = { events: accessSignals ? ["board_access_ended"] : [] } as ApiClient["manifest"];
  setHostedRpc(client.rpc, accessSignals);
  const inbox = createRoot((dispose) => {
    disposers.push(dispose);
    return createInbox(client, vi.fn());
  });
  return Object.assign(inbox, { client });
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("location", { reload: vi.fn() });
  vi.stubGlobal("sessionStorage", {});
  setAccessEndView(closePage);
});

afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose();
  setHostedRpc();
  vi.clearAllMocks();
  vi.clearAllTimers();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it("starts the private stream from an on-time first inbox cursor", async () => {
  let answer!: (page: unknown) => void;
  const pending = new Promise((resolve) => { answer = resolve; });
  const rpc = vi.fn(async (method) => method === "list_inbox" ? pending : { items: [], unread: 0 });
  const inbox = mount(rpc as ApiClient["rpc"]);
  expect(inbox.ready()).toBe(false);
  answer({ items: [], cursor: cursor(1), next: "next" });
  await flush();
  expect(rpc.mock.calls.map(([method]) => method)).not.toContain("list_boards");
  expect(EventStream).toHaveBeenCalledWith(expect.objectContaining({ after: cursor(1) }));
  expect(closePage).not.toHaveBeenCalled();
});

it("compares the board list after an overflow re-list and clears a page with a removed board", async () => {
  const shown = { id: crypto.randomUUID() };
  let seq = 1;
  const rpc = vi.fn(async (method, params) => {
    if (method === "list_inbox") return { items: [], cursor: cursor(seq), next: "next" };
    if (method === "list_boards") return params.after
      ? { items: seq === 3 ? [shown] : [] } : { items: [], next: "next" };
    if (method === "get_board") throw missing();
    return { unread: 0 };
  });
  const inbox = mount(rpc as ApiClient["rpc"]);
  await flush();
  inbox.client.shownBoards?.add(shown.id);
  for (const snapshot of [3, 5]) {
    seq = snapshot;
    overflow(seq - 1);
    await flush();
    expect(closePage).toHaveBeenCalledTimes(seq === 3 ? 0 : 1);
  }
  expect(rpc.mock.calls.filter(([method]) => method === "list_boards")).toHaveLength(4);
});

it("opens hosted views on the first inbox error or after five seconds and compares a delayed cursor", async () => {
  for (const outcome of ["error", "delay"]) {
    let answer!: (page: unknown) => void;
    const pending = new Promise((resolve) => { answer = resolve; });
    let reads = 0;
    const rpc = vi.fn(async (method) => {
      if (method === "list_boards") return { items: [] };
      if (method === "get_board") throw missing();
      if (method !== "list_inbox") return { unread: 0 };
      if (++reads === 1 && outcome === "error") throw new Error("Unavailable");
      return pending;
    });
    const inbox = mount(rpc as ApiClient["rpc"]);
    expect(inbox.ready()).toBe(false);
    if (outcome === "delay") {
      await vi.advanceTimersByTimeAsync(4_999);
      expect(inbox.ready()).toBe(false);
    }
    await vi.advanceTimersByTimeAsync(outcome === "delay" ? 1 : 0);
    expect(inbox.ready()).toBe(true);
    expect(inbox.controller.pageFailed).toBe(true);
    inbox.client.shownBoards?.add(crypto.randomUUID());
    if (outcome === "error") void inbox.controller.loadMore();
    else await vi.advanceTimersByTimeAsync(1_000);
    answer({ items: [], cursor: cursor(3), next: "next" });
    const clears = closePage.mock.calls.length;
    await flush();
    expect(closePage).toHaveBeenCalledTimes(clears + 1);
    disposers.pop()?.();
    vi.clearAllTimers();
  }
});

it("ends a stalled first inbox read at five seconds and retries to start the private stream", async () => {
  let first: AbortSignal | undefined;
  const rpc = vi.fn(async (method, _params, signal) => {
    if (method !== "list_inbox") return { unread: 0 };
    if (first) return pageAt(1);
    first = signal;
    return pendingRead(signal);
  });
  const inbox = mount(rpc as ApiClient["rpc"]);
  await vi.advanceTimersByTimeAsync(4_999);
  expect(first?.aborted).toBe(false);
  await vi.advanceTimersByTimeAsync(1);
  expect(inbox.ready()).toBe(true);
  expect(inbox.controller.pageFailed).toBe(true);
  expect(first?.aborted).toBe(true);
  await vi.advanceTimersByTimeAsync(1_000);
  expect(EventStream).toHaveBeenCalledWith(expect.objectContaining({ after: cursor(1) }));
});

it.each(["error", "slow", "timeout"])("protects views and recovers after a board check %s", async (mode) => {
  const board = { id: crypto.randomUUID() };
  let seq = 1;
  let reads = 0;
  const rpc = vi.fn(async (method, _params, signal) => {
    if (method === "list_inbox") return pageAt(seq);
    if (method !== "list_boards") return { unread: 0 };
    if (++reads > 1) return { items: [board] };
    if (mode === "error") throw new Error("Unavailable");
    if (mode === "slow") return new Promise((resolve) => setTimeout(() => resolve({ items: [board] }), 6_000));
    return pendingRead(signal);
  });
  const inbox = mount(rpc as ApiClient["rpc"]);
  await flush();
  inbox.client.shownBoards?.add(board.id);
  seq = 3;
  overflow(2);
  await flush();
  expect(inbox.ready()).toBe(true);
  if (mode !== "error") {
    await vi.advanceTimersByTimeAsync(4_999);
    expect(inbox.ready()).toBe(true);
    await vi.advanceTimersByTimeAsync(1);
    expect(inbox.ready()).toBe(false);
    if (mode === "timeout") await vi.advanceTimersByTimeAsync(55_000);
  }
  expect(EventStream).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(1_000);
  expect(inbox.ready()).toBe(true);
  expect(reads).toBe(mode === "slow" ? 1 : 2);
  expect(EventStream).toHaveBeenLastCalledWith(expect.objectContaining({ after: cursor(3) }));
  expect(closePage).not.toHaveBeenCalled();
});

it("keeps the first privacy deadline across overflow digests", async () => {
  let seq = 1;
  const rpc = vi.fn(async (method, _params, signal) => {
    if (method === "list_inbox") return pageAt(seq);
    if (method === "list_boards") return pendingRead(signal);
    return { unread: 0 };
  });
  const inbox = mount(rpc as ApiClient["rpc"]);
  await flush();
  inbox.client.shownBoards?.add(crypto.randomUUID());
  seq = 3;
  overflow(2);
  await flush();
  await vi.advanceTimersByTimeAsync(4_999);
  expect(inbox.ready()).toBe(true);
  seq = 5;
  overflow(4);
  await flush();
  await vi.advanceTimersByTimeAsync(1);
  expect(inbox.ready()).toBe(false);
});

it("starts the first private stream after a six-second board check", async () => {
  const board = { id: crypto.randomUUID() };
  let reads = 0;
  const rpc = vi.fn(async (method) => {
    if (method === "list_inbox") return pageAt(1);
    if (method !== "list_boards") return { unread: 0 };
    reads += 1;
    return new Promise((resolve) => setTimeout(() => resolve({ items: [board] }), 6_000));
  });
  const inbox = mount(rpc as ApiClient["rpc"], false);
  inbox.client.shownBoards?.add(board.id);
  await flush();
  await vi.advanceTimersByTimeAsync(5_000);
  expect(inbox.ready()).toBe(false);
  expect(EventStream).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1_000);
  expect(reads).toBe(1);
  expect(inbox.ready()).toBe(true);
  expect(EventStream).toHaveBeenCalledWith(expect.objectContaining({ after: cursor(1) }));
});

it("checks the board of a task selector result during an inbox re-list", async () => {
  const card = { id: "task", board_id: crypto.randomUUID() };
  let seq = 1;
  const rpc = vi.fn(async (method) => {
    if (method === "list_inbox") return pageAt(seq);
    if (method === "find_items") return { items: [card] };
    if (method === "list_boards") return { items: [] };
    if (method === "get_board") throw missing();
    return { unread: 0 };
  }) as unknown as ApiClient["rpc"];
  const inbox = mount(rpc);
  await flush();
  expect((await searchItems(inbox.client.rpc, "task", { preferBoard: "board", want: 1, maxPages: 1, slugOf: () => "tasks" })).items).toEqual([card]);
  seq = 3;
  overflow(2);
  await flush();
  expect(closePage).toHaveBeenCalledTimes(1);
});

it("checks a destination from the move selector during an inbox re-list", async () => {
  const board = { id: crypto.randomUUID() };
  let seq = 1;
  const rpc = vi.fn(async (method, params) => {
    if (method === "list_inbox") return pageAt(seq);
    if (method === "list_boards") return { items: params.member ? [board] : [] };
    if (method === "get_board") throw missing();
    return { unread: 0 };
  }) as unknown as ApiClient["rpc"];
  const inbox = mount(rpc);
  await flush();
  expect(await moveBoards(inbox.client.rpc, "source", true, inbox.controller.signal)).toEqual([board]);
  seq = 3;
  overflow(2);
  await flush();
  expect(closePage).toHaveBeenCalledTimes(1);
});

it("checks the ID of a board renamed across list pages and starts the stream", async () => {
  const board = { id: crypto.randomUUID(), slug: "z-original" };
  const first = Array.from({ length: 500 }, (_, n) => ({
    id: `board-${n}`, slug: `board-${String(n).padStart(3, "0")}`,
  }));
  let seq = 1;
  const rpc = vi.fn(async (method, params) => {
    if (method === "list_inbox") return pageAt(seq);
    if (method === "list_boards") {
      if (params.after) return { items: board.slug > params.after ? [board] : [] };
      const next = first.at(-1)!.slug;
      board.slug = "a-renamed";
      return { items: first, next };
    }
    if (method === "get_board") return { board };
    return { unread: 0 };
  });
  const inbox = mount(rpc as ApiClient["rpc"]);
  await flush();
  inbox.client.shownBoards?.add(board.id);
  seq = 3;
  overflow(2);
  await flush();
  expect(closePage).not.toHaveBeenCalled();
  expect(rpc).toHaveBeenCalledWith("get_board", { board: board.id }, expect.any(AbortSignal));
  expect(EventStream).toHaveBeenLastCalledWith(expect.objectContaining({ after: cursor(3) }));
});

it("checks boards shown before the first cursor on a hosted daemon without access events", async () => {
  let reply!: (page: unknown) => void;
  const pending = new Promise((resolve) => { reply = resolve; });
  const rpc = vi.fn(async (method) => {
    if (method === "list_inbox") return pending;
    if (method === "list_boards") return { items: [] };
    if (method === "get_board") throw missing();
    return { unread: 0 };
  });
  const inbox = mount(rpc as ApiClient["rpc"], false);
  expect(inbox.ready()).toBe(true);
  inbox.client.shownBoards?.add(crypto.randomUUID());
  reply(pageAt(1));
  await flush();
  expect(closePage).toHaveBeenCalledTimes(1);
});

it("finishes a running board check before one follow-up check after new overflows", async () => {
  const board = { id: crypto.randomUUID() };
  let seq = 1;
  let active = 0;
  let maxActive = 0;
  let started = 0;
  let aborted = 0;
  let completed = 0;
  const rpc = vi.fn(async (method, _params, signal) => {
    if (method === "list_inbox") return pageAt(seq);
    if (method !== "list_boards") return { unread: 0 };
    started += 1;
    active += 1;
    maxActive = Math.max(maxActive, active);
    return new Promise((resolve, reject) => {
      const done = () => {
        active -= 1;
        aborted += 1;
        reject(signal.reason);
      };
      signal.addEventListener("abort", done);
      setTimeout(() => {
        signal.removeEventListener("abort", done);
        active -= 1;
        completed += 1;
        resolve({ items: [board] });
      }, 6_000);
    });
  });
  const inbox = mount(rpc as ApiClient["rpc"]);
  await flush();
  inbox.client.shownBoards?.add(board.id);
  seq = 3;
  overflow(2);
  await flush();
  await vi.advanceTimersByTimeAsync(2_000);
  seq = 5;
  overflow(4);
  await flush();
  await vi.advanceTimersByTimeAsync(1_000);
  seq = 7;
  overflow(6);
  await flush();
  expect(aborted).toBe(0);
  expect(started).toBe(1);
  expect(maxActive).toBe(1);
  await vi.advanceTimersByTimeAsync(1_999);
  expect(inbox.ready()).toBe(true);
  await vi.advanceTimersByTimeAsync(1);
  expect(inbox.ready()).toBe(false);
  await vi.advanceTimersByTimeAsync(1_000);
  expect(completed).toBe(1);
  expect(started).toBe(2);
  expect(maxActive).toBe(1);
  expect(inbox.ready()).toBe(false);
  expect(EventStream).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(6_000);
  expect(completed).toBe(2);
  expect(started).toBe(2);
  expect(aborted).toBe(0);
  expect(maxActive).toBe(1);
  expect(inbox.ready()).toBe(true);
  expect(EventStream).toHaveBeenLastCalledWith(expect.objectContaining({ after: cursor(7) }));
  expect(closePage).not.toHaveBeenCalled();
});

it("pauses after three overflowed checks and opens from a checked cursor after a retry", async () => {
  const board = { id: crypto.randomUUID() };
  let seq = 1;
  let finish!: () => void;
  const rpc = vi.fn(async (method) => {
    if (method === "list_inbox") return pageAt(seq);
    if (method === "list_boards") await new Promise<void>((resolve) => { finish = resolve; });
    return { items: [board], unread: 0 };
  });
  const inbox = mount(rpc as Rpc);
  await flush();
  inbox.client.shownBoards?.add(board.id);
  overflow(++seq);
  await flush();
  for (let run = 0; run < 3; run++) {
    overflow(++seq);
    finish();
    await flush();
  }
  const checks = () => rpc.mock.calls.filter(([method]) => method === "list_boards").length;
  expect(checks()).toBe(3);
  await vi.advanceTimersByTimeAsync(4_999);
  expect(inbox.ready()).toBe(true);
  await vi.advanceTimersByTimeAsync(1);
  expect(inbox.ready()).toBe(false);
  expect(inbox.retryBoardCheck()).toBeTypeOf("function");
  expect(EventStream).toHaveBeenCalledTimes(1);
  overflow(++seq);
  await vi.advanceTimersByTimeAsync(60_000);
  expect(checks()).toBe(3);
  inbox.retryBoardCheck()!();
  await flush();
  expect(checks()).toBe(4);
  expect(inbox.ready()).toBe(false);
  finish();
  await flush();
  expect(inbox.ready()).toBe(true);
  expect(EventStream).toHaveBeenLastCalledWith(expect.objectContaining({ after: cursor(seq) }));
  expect(closePage).not.toHaveBeenCalled();
});

it("observes selector boards through wrapped client RPC calls", async () => {
  const moveBoard = { id: crypto.randomUUID(), slug: "move", name: "Move" };
  const depBoard = { id: crypto.randomUUID(), slug: "dep", name: "Dep" };
  const taskCard = { id: "tsk_1", board_id: crypto.randomUUID(), number: 1, title: "Task" };
  const unshownBoard = { id: crypto.randomUUID(), slug: "unshown", name: "Unshown" };
  const cancelledBoard = { id: crypto.randomUUID(), slug: "cancelled", name: "Cancelled" };
  const bypassedBoard = { id: crypto.randomUUID(), slug: "bypassed", name: "Bypassed" };
  let seq = 1;
  let phase: "selectors" | "cancelled" | "bypass" | "check1" | "check2" = "selectors";
  const checkedIds: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (_url: string, init?: RequestInit) => {
    const { method, params } = JSON.parse(String(init?.body)) as { method: string; params: Record<string, unknown> };
    const ok = (result: unknown) => new Response(JSON.stringify({ ok: true, result }), { status: 200 });
    if (method === "list_inbox") return ok(pageAt(seq));
    if (method === "inbox_counts") return ok({ unread: 0 });
    if (method === "find_items") return ok({ items: [taskCard] });
    if (method === "list_boards") {
      if (phase === "cancelled") return ok({ items: [cancelledBoard] });
      if (phase === "bypass") return ok({ items: [bypassedBoard] });
      if (phase === "check1") return ok({ items: [unshownBoard] });
      if (phase === "check2") return ok({ items: [] });
      return ok({ items: params.member ? [moveBoard] : [depBoard] });
    }
    if (method === "get_board") {
      checkedIds.push(String(params.board));
      if (phase === "check1" && params.board === taskCard.board_id) {
        return new Response(JSON.stringify({ ok: false, error: { code: "not_found", message: "Board not found", retryable: false } }), { status: 404 });
      }
      return ok({ board: { id: params.board, slug: "kept" } });
    }
    return ok({});
  }));
  const client = new ApiClient("bat_test");
  client.manifest = { events: ["board_access_ended"] } as ApiClient["manifest"];
  setHostedRpc(client.rpc, true);
  const inbox = createRoot((dispose) => {
    disposers.push(dispose);
    return createInbox(client, vi.fn());
  });
  await flush();
  const paneRpc: Rpc = (method, params, signal, meta) => client.rpc(method, params, signal, meta);
  const favRpc = favoritePanel(client.rpc, "brd_open#1", vi.fn(), vi.fn()).rpc;
  expect(await moveBoards(paneRpc, "source", true, inbox.controller.signal)).toEqual([moveBoard]);
  expect(await allBoards({ rpc: favRpc }, inbox.controller.signal)).toEqual([depBoard]);
  expect((await searchItems(paneRpc, "task", { preferBoard: "board", want: 1, maxPages: 1, slugOf: () => "tasks" })).items).toEqual([taskCard]);
  phase = "cancelled";
  const aborted = new AbortController();
  aborted.abort();
  await client.rpc("list_boards", {}, aborted.signal);
  phase = "bypass";
  await client.compareBoardsPage(undefined, inbox.controller.signal);
  phase = "check1";
  seq = 3;
  overflow(2);
  await flush();
  expect(checkedIds).toEqual(expect.arrayContaining([moveBoard.id, depBoard.id, taskCard.board_id]));
  expect(closePage).toHaveBeenCalledTimes(1);
  checkedIds.length = 0;
  phase = "check2";
  seq = 5;
  overflow(4);
  await flush();
  expect(checkedIds).not.toContain(unshownBoard.id);
  expect(checkedIds).not.toContain(cancelledBoard.id);
  expect(checkedIds).not.toContain(bypassedBoard.id);
});
