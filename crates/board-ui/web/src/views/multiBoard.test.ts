import { afterEach, expect, it, vi } from "vitest";
import type { ApiClient } from "../api/client";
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

function hostedStream() {
  const missing = new Set(["brd_0"]);
  const omitted = new Set<string>();
  const entries = new Map<string, BoardEntry>();
  const cursor = "dbs_test.1.tag";
  for (let n = 0; n < 201; n++) {
    const id = `brd_${n}`;
    let reloaded: ((cursor: string) => void) | undefined;
    const controller = {
      onReloaded: (listener: (cursor: string) => void) => { reloaded = listener; return () => {}; },
      store: { cursor, lastSeq: 1, boardDeleted: false },
      applyEvent: vi.fn(),
      isDisposed: false,
      suspendGrant: vi.fn(() => { controller.store.boardDeleted = true; }),
      reset: vi.fn(async () => {
        if (missing.has(id)) {
          controller.suspendGrant();
        } else if (!controller.isDisposed) {
          controller.store.boardDeleted = false;
          reloaded?.(cursor);
        }
      }),
    };
    entries.set(id, { id, controller } as unknown as BoardEntry);
  }
  const rpc = vi.fn().mockImplementation((method) => Promise.resolve(method === "list_boards"
    ? { items: [...entries.values()].filter(({ id }) => !missing.has(id) && !omitted.has(id)).map(({ id }) => ({ id })) }
    : { events: [], cursor }));
  const client = { token: "token", agent: { id: "agt_self" }, manifest: { features: ["board.join_requires_grant"] }, rpc } as unknown as ApiClient;
  const stream = new MultiBoardStream({
    client, entries, presence: null, hasInbox: false, poll: true,
    onState: vi.fn(), onUnauthorized: vi.fn(), onEvent: vi.fn(),
  });
  for (const entry of entries.values()) stream.attach(entry);
  stream.queueRestart();
  return { stream, rpc, entries, missing, omitted };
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
    expect(lost?.store.boardDeleted).toBe(true);
    stream.queueRestart();
    await Promise.resolve();
    expect(vi.mocked(EventStream).mock.calls.at(-1)?.[0].path).toBe("/api/v1/events");
    missing.clear();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(lost?.store.boardDeleted).toBe(false);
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
    expect(restored?.store.boardDeleted).toBe(false);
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
    expect(entries.get("brd_0")?.controller.store.boardDeleted).toBe(false);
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
