import { afterEach, expect, it, vi } from "vitest";
import type { ApiClient } from "../api/client";
import type { BoardSummary } from "../api/types";
import { EventStream, type StreamOptions } from "../api/sse";
import { MultiBoardStream, type BoardEntry } from "./multiBoard";

vi.mock("../api/sse", () => ({
  EventStream: vi.fn(class {
    readonly resumePoint: string;
    constructor(options: StreamOptions) { this.resumePoint = options.after; }
    close() {}
  }),
}));
vi.mock("./BoardPicker", () => ({
  allBoards: (client: ApiClient) => client.rpc("list_boards", {}).then((page) => page.items),
}));
vi.mock("./PullRequests", () => ({ hasPullRequests: vi.fn() }));
vi.mock("./BoardView", () => ({ ItemPanel: vi.fn() }));

afterEach(() => {
  vi.clearAllMocks();
  vi.useRealTimers();
});

function hostedStream(onBoards?: (boards: BoardSummary[]) => void, count = 201) {
  const missing = new Set(["brd_0"]);
  const omitted = new Set<string>();
  const discovered: BoardSummary[] = [];
  const entries = new Map<string, BoardEntry>();
  const cursor = "dbs_test.1.tag";
  const add = (id: string) => {
    let reloaded: ((cursor: string) => void) | undefined;
    const controller = {
      onReloaded: (listener: (cursor: string) => void) => { reloaded = listener; return () => {}; },
      store: { cursor, lastSeq: 1, boardUnavailable: false },
      applyEvent: vi.fn(),
      isDisposed: false,
      suspendGrant: vi.fn(() => { controller.store.boardUnavailable = true; }),
      reset: vi.fn(async () => {
        if (missing.has(id)) {
          controller.suspendGrant();
        } else if (!controller.isDisposed) {
          controller.store.boardUnavailable = false;
          reloaded?.(cursor);
        }
      }),
    };
    const entry = { id, controller } as unknown as BoardEntry;
    entries.set(id, entry);
    stream.attach(entry);
    return entry;
  }
  const rpc = vi.fn().mockImplementation(async (method, params) => {
    if (method === "list_boards") {
      const held = [...entries.keys()].filter((id) => !missing.has(id) && !omitted.has(id) && !discovered.some((board) => board.id === id));
      return { items: [...held.map((id) => ({ id })), ...discovered] };
    }
    if (method === "get_board" && missing.has(params.board)) throw { code: "not_found" };
    return { events: [], cursor };
  });
  const client = { token: "token", agent: { id: "agt_self" }, manifest: { features: ["board.join_requires_grant"] }, rpc } as unknown as ApiClient;
  const stream = new MultiBoardStream({
    client, entries, presence: null, hasInbox: false, poll: true,
    onState: vi.fn(), onUnauthorized: vi.fn(), onEvent: vi.fn(),
    onBoards,
  });
  for (let n = 0; n < count; n++) add(`brd_${n}`);
  stream.queueRestart();
  return { stream, rpc, entries, missing, omitted, discovered, add };
}

it("uses the hosted all-board SSE path above 200 loaded boards", async () => {
  vi.useFakeTimers();
  const { stream, entries } = hostedStream();
  try {
    await Promise.resolve();
    const options = vi.mocked(EventStream).mock.calls[0]?.[0] as StreamOptions;
    expect(options.path).toBe("/api/v1/events");
    await vi.advanceTimersByTimeAsync(15_000);
    expect(entries.get("brd_0")?.controller.suspendGrant).toHaveBeenCalledOnce();
  } finally {
    stream.dispose();
  }
});

it("uses the hosted all-board poll above 200 loaded boards", async () => {
  const { stream, rpc } = hostedStream();
  try {
    await Promise.resolve();
    const options = vi.mocked(EventStream).mock.calls[0]?.[0] as StreamOptions;
    const signal = new AbortController().signal;
    await options.poll?.("dbs_test.1.tag", 25, signal);
    expect(rpc).toHaveBeenCalledWith("events_after", {
      after: "dbs_test.1.tag", boards: [], limit: 25, budgeted: true,
    }, signal);
  } finally {
    stream.dispose();
  }
});


it("refreshes a regranted board between inventory checks", async () => {
  const { stream, entries, missing } = hostedStream();
  try {
    missing.clear();
    await Promise.resolve();
    const options = vi.mocked(EventStream).mock.calls[0]?.[0] as StreamOptions;
    const entry = entries.get("brd_1");
    const joined = { cursor: "dbs_test.2.tag", seq: 2, at: 2, actor: null, actor_name: "admin",
      kind: "member_joined", board: "brd_1", data: { agent: { id: "agt_self" } } };
    options.handlers.event({ ...joined, seq: 1 });
    expect(entry?.controller.reset).not.toHaveBeenCalled();
    options.handlers.event(joined);
    expect(entry?.controller.reset).toHaveBeenCalledOnce();
  } finally {
    stream.dispose();
  }
});

it("keeps checking grants and restores a board after dropping from 201 to 200", async () => {
  vi.useFakeTimers();
  const { stream, entries, missing } = hostedStream();
  try {
    await Promise.resolve();
    const lost = entries.get("brd_0")?.controller;
    await vi.advanceTimersByTimeAsync(15_000);
    expect(lost?.store.boardUnavailable).toBe(true);
    stream.queueRestart();
    await Promise.resolve();
    expect(vi.mocked(EventStream).mock.calls.at(-1)?.[0].path).toBe("/api/v1/events");
    missing.clear();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(lost?.store.boardUnavailable).toBe(false);
    expect(lost?.isDisposed).toBe(false);
  } finally {
    stream.dispose();
  }
});

it("restores a suspended controller when the inventory stays the same", async () => {
  vi.useFakeTimers();
  const { stream, entries, missing } = hostedStream();
  try {
    missing.clear();
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(15_000);
    const restored = entries.get("brd_0")?.controller;
    restored?.suspendGrant();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(restored?.store.boardUnavailable).toBe(false);
    expect(vi.mocked(EventStream).mock.calls.length).toBeGreaterThan(1);
  } finally {
    stream.dispose();
  }
});

it("keeps a readable board omitted by the grant inventory", async () => {
  vi.useFakeTimers();
  const { stream, entries, missing, omitted } = hostedStream();
  try {
    missing.clear();
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(15_000);
    omitted.add("brd_0");
    await vi.advanceTimersByTimeAsync(15_000);
    expect(entries.get("brd_0")?.controller.store.boardUnavailable).toBe(false);
    const retained = entries.get("brd_1")?.controller;
    expect(retained?.reset).toHaveBeenCalledOnce();
    const connections = vi.mocked(EventStream).mock.calls.length;
    await vi.advanceTimersByTimeAsync(30_000);
    expect(retained?.reset).toHaveBeenCalledOnce();
    expect(vi.mocked(EventStream)).toHaveBeenCalledTimes(connections);
    missing.add("brd_0");
    await vi.advanceTimersByTimeAsync(15_000);
    expect(entries.get("brd_0")?.controller.store.boardUnavailable).toBe(true);
    expect(retained?.reset).toHaveBeenCalledTimes(2);
  } finally {
    stream.dispose();
  }
});

it("reconciles board summaries discovered after the view opens", async () => {
  vi.useFakeTimers();
  const { stream, entries, missing, discovered, add } = hostedStream((boards) => {
    for (const board of boards) {
      if (!entries.has(board.id)) void add(board.id).controller.reset();
    }
  }, 1);
  try {
    missing.clear();
    await vi.advanceTimersByTimeAsync(15_000);
    discovered.push({ id: "brd_new", slug: "new", name: "New" } as BoardSummary);
    await vi.advanceTimersByTimeAsync(15_000);
    expect(entries.get("brd_new")?.controller.reset).toHaveBeenCalledOnce();
    expect(vi.mocked(EventStream).mock.calls.at(-1)?.[0].path).toBe("/api/v1/events?board=brd_0&board=brd_new");
  } finally {
    stream.dispose();
  }
});

it("refreshes retained dependency counts when the grant inventory changes", async () => {
  vi.useFakeTimers();
  const { stream, entries, missing } = hostedStream();
  try {
    missing.clear();
    await Promise.resolve();
    const retained = entries.get("brd_1")?.controller;
    await vi.advanceTimersByTimeAsync(15_000);
    expect(retained?.reset).not.toHaveBeenCalled();
    missing.add("brd_0");
    await vi.advanceTimersByTimeAsync(15_000);
    expect(retained?.reset).toHaveBeenCalledOnce();
  } finally {
    stream.dispose();
  }
});
