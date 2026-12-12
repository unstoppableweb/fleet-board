import { afterEach, expect, it, vi } from "vitest";
import type { ApiClient } from "../api/client";
import { EventStream, type StreamOptions } from "../api/sse";
import { MultiBoardStream, type BoardEntry } from "./multiBoard";

vi.mock("../api/sse", () => ({
  EventStream: vi.fn(class { close() {} }),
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
  const entries = new Map<string, BoardEntry>();
  const cursor = "dbs_test.1.tag";
  for (let n = 0; n < 201; n++) {
    const id = `brd_${n}`;
    entries.set(id, {
      id,
      controller: { store: { cursor, lastSeq: 1 }, applyEvent: vi.fn(), isDisposed: false, reset: vi.fn(async function (this: { isDisposed: boolean }) {
        this.isDisposed = true;
      }) },
    } as unknown as BoardEntry);
  }
  const rpc = vi.fn().mockImplementation((method) => Promise.resolve(method === "list_boards"
    ? { items: [...entries.values()].slice(1).map(({ id }) => ({ id })) }
    : { events: [], cursor }));
  const client = { token: "token", agent: { id: "agt_self" }, manifest: { features: ["board.join_requires_grant"] }, rpc } as unknown as ApiClient;
  const stream = new MultiBoardStream({
    client, entries, presence: null, hasInbox: false, poll: true,
    onState: vi.fn(), onUnauthorized: vi.fn(), onEvent: vi.fn(),
  });
  stream.queueRestart();
  return { stream, rpc, entries };
}

it("uses the hosted all-board SSE path above 200 loaded boards", async () => {
  vi.useFakeTimers();
  const { stream, entries } = hostedStream();
  try {
    await Promise.resolve();
    const options = vi.mocked(EventStream).mock.calls[0]?.[0] as StreamOptions;
    expect(options.path).toBe("/api/v1/events");
    await vi.advanceTimersByTimeAsync(15_000);
    expect(entries.get("brd_0")?.controller.reset).toHaveBeenCalledOnce();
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
  const { stream, entries } = hostedStream();
  try {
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
