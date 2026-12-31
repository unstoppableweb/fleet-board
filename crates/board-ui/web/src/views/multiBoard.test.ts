import { afterEach, expect, it, vi } from "vitest";
import { createRoot, createSignal } from "solid-js";
import type { ApiClient } from "../api/client";
import type { Board, BoardInfo, BoardSummary, ItemCard, Status } from "../api/types";
import { BoardStore } from "../store/board";
import { setAccessEndView, setHostedRpc } from "../accessEnd";
import { EventStream, type StreamOptions } from "../api/sse";
import { ItemPanel } from "./BoardView";
import { settingsSnapshot } from "./BoardSettings";
import { createMultiBoardPanelState, MultiBoardItemPanel, MultiBoardStream, type BoardEntry } from "./multiBoard";
import { favoriteBoardGroup, favoritePanel, favoritesLoading, filterBoardScope, pageBoardIds, pagingReady, resetOnEverySnapshot, watchBoardAlias } from "./UnifiedView";

vi.mock("solid-js/web", async (importOriginal) => ({
  ...await importOriginal<typeof import("solid-js/web")>(),
  delegateEvents: vi.fn(),
}));
vi.mock("../api/sse", () => ({
  EventStream: vi.fn(class {
    readonly resumePoint: string;
    constructor(options: StreamOptions) { this.resumePoint = options.after; }
    close() {}
  }),
}));
vi.mock("./BoardPicker", async (importOriginal) => ({
  allBoards: (await importOriginal<typeof import("./BoardPicker")>()).allBoards,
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
      store: { cursor, lastSeq: 1, boardUnavailable: false, roles: true, admin: null, membershipFailed: true, board: (): unknown => null },
      retryMembership: vi.fn(),
      applyEvent: vi.fn(),
      isDisposed: false,
      suspendGrant: vi.fn(() => { controller.store.boardUnavailable = true; }),
      reset: vi.fn(async () => {
        await Promise.resolve();
        if (missing.has(id)) {
          controller.suspendGrant();
        } else if (!controller.isDisposed) {
          controller.store.boardUnavailable = false;
          reloaded?.(cursor);
        }
      }),
    };
    const entry = { id, controller, view: { board: vi.fn() } } as unknown as BoardEntry;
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
  return { stream, rpc, client, entries, missing, omitted, discovered, add };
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

it.each([true, false])("ends access after a denied grant probe only for a displayed board (%s)", async (displayed) => {
  vi.useFakeTimers();
  const showNotice = vi.fn();
  const { stream, client, entries, missing, omitted } = hostedStream();
  setAccessEndView(showNotice);
  setHostedRpc(client.rpc);
  vi.stubGlobal("location", { reload: vi.fn() });
  vi.stubGlobal("sessionStorage", {});
  try {
    // Outside the capped list but readable, then denied: the scoped probe path.
    missing.clear();
    omitted.add("brd_0");
    const controller = entries.get("brd_0")!.controller;
    if (displayed) controller.store.board = () => ({}) as Board;
    await Promise.resolve();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(showNotice).not.toHaveBeenCalled();
    missing.add("brd_0");
    await vi.advanceTimersByTimeAsync(15_000);
    expect(controller.suspendGrant).toHaveBeenCalledOnce();
    expect(showNotice).toHaveBeenCalledTimes(displayed ? 1 : 0);
  } finally {
    stream.dispose();
    setHostedRpc();
    vi.unstubAllGlobals();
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

it.each(["self-grant", "snapshot"])("ignores a stale omission denial after %s", async (evidence) => {
  vi.useFakeTimers();
  const { stream, entries, rpc, missing, omitted } = hostedStream();
  try {
    missing.clear();
    omitted.add("brd_0");
    await vi.advanceTimersByTimeAsync(15_000);
    const controller = entries.get("brd_0")!.controller;
    let deny = (_error: unknown) => {};
    const reply = new Promise((_, reject) => { deny = reject; });
    const fixture = rpc.getMockImplementation()!;
    rpc.mockImplementation((method, params) => method === "get_board" ? reply : fixture(method, params));
    await vi.advanceTimersByTimeAsync(15_000);
    expect(rpc).toHaveBeenCalledWith("get_board", { board: "brd_0" });
    const joined = {
      cursor: "dbs_test.3.tag", seq: 3, at: 3, actor: null, actor_name: "admin",
      kind: "member_joined", board: "brd_0", data: { agent: { id: "agt_self" } },
    };
    if (evidence === "self-grant") vi.mocked(EventStream).mock.lastCall?.[0].handlers.event(joined);
    else await controller.reset();
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.reset).toHaveBeenCalledTimes(2);
    deny({ code: "not_found" });
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.suspendGrant).not.toHaveBeenCalled();
    expect(controller.store.boardUnavailable).toBe(false);
  } finally {
    stream.dispose();
  }
});

it.each(["grant", "denial", "dispose", "inventory"] as const)("settles a transient discovery after %s", async (outcome) => {
  vi.useFakeTimers();
  const collect = vi.fn((boards: BoardSummary[]) => {
    for (const { id } of boards) if (!entries.has(id)) add(id);
  });
  const { stream, rpc, add, entries, missing, omitted } = hostedStream(collect);
  try {
    missing.clear();
    const board = { id: "brd_outside", slug: "outside", name: "Outside" };
    if (outcome === "grant") omitted.add(board.id);
    const fixture = rpc.getMockImplementation()!;
    const scoped = vi.fn()
      .mockRejectedValueOnce({ code: "unavailable", retryable: true })
      .mockImplementation(async () => {
        if (outcome === "denial") throw { code: "not_found" };
        return { board };
      });
    rpc.mockImplementation((method, params) => method === "get_board" ? scoped() : fixture(method, params));
    await vi.advanceTimersByTimeAsync(0);
    const joined = {
      cursor: "dbs_test.3.tag", seq: 3, at: 3, actor: null, actor_name: "admin",
      kind: "member_joined", board: board.id, data: { agent: { id: "agt_self" } },
    };
    const event = vi.mocked(EventStream).mock.lastCall?.[0].handlers.event;
    event?.(joined);
    await vi.advanceTimersByTimeAsync(0);
    if (outcome === "dispose" || outcome === "inventory") event?.(joined);
    expect(scoped).toHaveBeenCalledOnce();
    if (outcome === "dispose") stream.dispose();
    if (outcome === "inventory") add(board.id);
    await vi.advanceTimersByTimeAsync(outcome === "grant" ? 15_000 : 75_000);
    expect(scoped).toHaveBeenCalledTimes(outcome === "dispose" || outcome === "inventory" ? 1 : 2);
    if (outcome === "grant") {
      expect(collect).toHaveBeenCalledExactlyOnceWith([board]);
      expect(entries.has(board.id)).toBe(true);
    }
    else if (outcome !== "inventory") expect(collect).not.toHaveBeenCalled();
  } finally {
    stream.dispose();
  }
});

it("keeps the board heading neutral and uses each favorite's own status glyph", () => {
  const store = new BoardStore();
  vi.spyOn(store, "status").mockReturnValue({ category: "active" } as Status);
  const group = favoriteBoardGroup({ id: "brd_a", store }, "orchard", ["tsk_1", "tsk_2"], 2);
  expect(group.category).toBe("unknown");
  expect(group.rowCategory?.({ id: "tsk_1", status_category: "done" } as ItemCard)).toBe("done");
  expect(group.rowCategory?.({ id: "tsk_2", status_id: "sts_a" } as ItemCard)).toBe("active");
});

it("replaces an unavailable favorite address but pushes an explicit close", async () => {
  const close = vi.fn();
  const replaceItem = vi.fn();
  const missing = { code: "not_found" };
  const request = vi.fn().mockRejectedValue(missing);
  const ref = "brd_a#1";
  const panel = favoritePanel(request, ref, close, replaceItem);
  await expect(panel.rpc("get_item", { item: "tsk_related" })).rejects.toBe(missing);
  panel.close();
  expect(close).toHaveBeenCalledOnce();
  expect(replaceItem).not.toHaveBeenCalled();
  await expect(panel.rpc("get_item", { item: ref })).rejects.toBe(missing);
  panel.close();
  expect(replaceItem).toHaveBeenCalledOnce();
  expect(close).toHaveBeenCalledOnce();
});

it("registers a readable move destination before resolving the open favorite", async () => {
  const board = { id: "brd_new", slug: "destination" };
  const entries = new Map<string, BoardSummary>();
  const open = vi.fn();
  const dispose = createRoot((dispose) => {
    watchBoardAlias(() => [], () => board.id, async () => ({ board } as BoardInfo),
      (slug, id) => open(slug, entries.get(id)), undefined,
      (boards) => boards.forEach((entry) => entries.set(entry.id, entry)));
    return dispose;
  });
  try {
    await Promise.resolve();
    expect(open).toHaveBeenCalledExactlyOnceWith(board.id, board);
  } finally {
    dispose();
  }
});

it("resolves a denied former slug when its board returns to the view", async () => {
  vi.useFakeTimers();
  const [boards, setBoards] = createSignal<readonly string[]>([]);
  const read = vi.fn()
    .mockRejectedValueOnce({ code: "not_found" })
    .mockResolvedValueOnce({ board: { id: "brd_returned", slug: "current" } });
  const found = vi.fn();
  const dispose = createRoot((dispose) => {
    watchBoardAlias(boards, () => "old", read, found);
    return dispose;
  });
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(found).not.toHaveBeenCalled();
    setBoards(["brd_returned"]);
    await vi.advanceTimersByTimeAsync(0);
    expect(read.mock.calls).toEqual([["old"], ["old"]]);
    expect(found).toHaveBeenCalledExactlyOnceWith("old", "brd_returned");
  } finally {
    dispose();
  }
});

it("resolves the open item's route when the same board changes slug twice", async () => {
  const [slug, rename] = createSignal("alpha");
  const [route, replaceRoute] = createSignal("alpha");
  const boards = ["brd_renamed"];
  const found = vi.fn();
  const read = vi.fn((address: string) => address === slug() ? undefined
    : Promise.resolve({ board: { id: boards[0], slug: slug() } } as BoardInfo));
  const dispose = createRoot((dispose) => {
    watchBoardAlias(() => boards, route, read, found);
    return dispose;
  });
  try {
    rename("beta");
    replaceRoute("beta");
    await Promise.resolve();
    found.mockClear();
    rename("gamma");
    await Promise.resolve();
    expect(found).toHaveBeenCalledExactlyOnceWith("beta", "brd_renamed");
  } finally {
    dispose();
  }
});

it("retries a denied discovery when a newer self-grant is pending", async () => {
  vi.useFakeTimers();
  const { stream, entries, rpc, add } = hostedStream((boards) => {
    for (const { id } of boards) add(id);
  });
  try {
    const board = { id: "brd_outside", slug: "outside", name: "Outside" };
    let deny = (_error: unknown) => {};
    rpc.mockImplementationOnce(() => new Promise((_, reject) => { deny = reject; }))
      .mockResolvedValueOnce({ board });
    await vi.advanceTimersByTimeAsync(0);
    const event = vi.mocked(EventStream).mock.lastCall?.[0].handlers.event;
    const joined = { cursor: "dbs_test.2.tag", seq: 2, at: 2, actor: null, actor_name: "admin",
      kind: "member_joined", board: board.id, data: { agent: { id: "agt_self" } } };
    event?.(joined);
    event?.({ ...joined, seq: 3, cursor: "dbs_test.3.tag" } as typeof joined);
    expect(rpc).toHaveBeenCalledOnce();
    deny({ code: "not_found" });
    await vi.advanceTimersByTimeAsync(0);
    expect(rpc).toHaveBeenCalledTimes(2);
    expect(entries.has(board.id)).toBe(true);
  } finally {
    stream.dispose();
  }
});

it("refreshes retained panels while a self-granted board loads", async () => {
  vi.useFakeTimers();
  const { stream, entries, rpc, add, missing } = hostedStream((boards) => {
    for (const { id } of boards) add(id);
    return new Promise<void>(() => {});
  });
  try {
    missing.clear();
    const board = { id: "brd_outside", slug: "outside", name: "Outside" };
    const retained = entries.get("brd_0")!;
    const reload = vi.fn();
    stream.onReload(retained, reload);
    rpc.mockResolvedValueOnce({ board });
    await vi.advanceTimersByTimeAsync(0);
    const joined = { cursor: "dbs_test.2.tag", seq: 2, at: 2, actor: null, actor_name: "admin",
      kind: "member_joined", board: board.id, data: { agent: { id: "agt_self" } } };
    vi.mocked(EventStream).mock.lastCall?.[0].handlers.event(joined);
    await vi.advanceTimersByTimeAsync(0);
    expect(entries.has(board.id)).toBe(true);
    expect(retained.controller.reset).toHaveBeenCalledOnce();
    expect(reload).toHaveBeenCalledOnce();
    expect(entries.get(board.id)?.controller.reset).not.toHaveBeenCalled();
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

it("supersedes a pending snapshot when the stream resets", async () => {
  const { stream, entries, missing } = hostedStream(undefined, 2);
  try {
    missing.clear();
    await Promise.resolve();
    const entry = entries.get("brd_0")!;
    const reset = vi.mocked(entry.controller.reset);
    let respond = () => {};
    reset.mockImplementationOnce(() => new Promise<void>((resolve) => { respond = resolve; }));
    const pending = stream.load(entry, true);
    vi.mocked(EventStream).mock.lastCall?.[0].handlers.reset?.();
    expect(reset).toHaveBeenCalledTimes(2);
    respond();
    await pending;
  } finally {
    stream.dispose();
  }
});

it("refreshes retained panels while a newly listed board loads", async () => {
  vi.useFakeTimers();
  const discovery = new Promise<void>(() => {});
  const { stream, entries, missing, discovered } = hostedStream(() => discovery, 1);
  try {
    const retained = entries.get("brd_0")!;
    const reload = vi.fn();
    stream.onReload(retained, reload);
    missing.clear();
    await vi.advanceTimersByTimeAsync(15_000);
    discovered.push({ id: "brd_new", slug: "new", name: "New" } as BoardSummary);
    await vi.advanceTimersByTimeAsync(15_000);
    expect(retained.controller.reset).toHaveBeenCalledOnce();
    expect(reload).toHaveBeenCalledOnce();
  } finally {
    stream.dispose();
  }
});

it("revalidates retained panels when a grant is lost during discovery", async () => {
  vi.useFakeTimers();
  const discovery = new Promise<void>(() => {});
  const { stream, entries, missing, discovered } = hostedStream(() => discovery, 2);
  try {
    missing.clear();
    const retained = entries.get("brd_1")!;
    const revalidate = vi.fn();
    stream.onReload(retained, revalidate);
    await vi.advanceTimersByTimeAsync(15_000);
    missing.add("brd_0");
    discovered.push({ id: "brd_new", slug: "new", name: "New" } as BoardSummary);
    await vi.advanceTimersByTimeAsync(15_000);
    expect(entries.get("brd_0")?.controller.store.boardUnavailable).toBe(true);
    expect(revalidate).toHaveBeenCalledOnce();
  } finally {
    stream.dispose();
  }
});

it("settles discovery from the active snapshot while the superseded read remains pending", async () => {
  vi.useFakeTimers();
  const { stream, entries, missing } = hostedStream(undefined, 2);
  try {
    missing.clear();
    const entry = entries.get("brd_0")!;
    vi.mocked(entry.controller.reset).mockImplementationOnce(() => new Promise<void>(() => {}));
    const settled = vi.fn();
    void stream.load(entry, true).then(settled);
    await vi.advanceTimersByTimeAsync(0);
    vi.mocked(EventStream).mock.lastCall?.[0].handlers.reset?.();
    await vi.advanceTimersByTimeAsync(0);
    expect(settled).toHaveBeenCalledOnce();
  } finally {
    stream.dispose();
  }
});

it("keeps the settings mount bound to the last snapshot during grant recovery", () => {
  const previous = { id: "brd_settings", name: "Settings", slug: "settings" } as Board;
  const fresh = { ...previous, name: "Updated" };
  expect(settingsSnapshot(null, previous)).toBe(previous);
  expect(settingsSnapshot(fresh, previous)).toBe(fresh);
});

it("scopes a self-grant for a pruned board before applying the all-board filter", async () => {
  vi.useFakeTimers();
  const collect = vi.fn();
  const { stream, entries, rpc, missing } = hostedStream(collect, 202);
  try {
    await vi.advanceTimersByTimeAsync(15_000);
    const board = { id: "brd_0", slug: "restored", name: "Restored" };
    stream.pruneUnavailable(undefined, (entry) => {
      stream.drop(entry);
      entries.delete(entry.id);
    });
    expect(entries.has(board.id)).toBe(false);
    stream.queueRestart();
    await vi.advanceTimersByTimeAsync(0);
    collect.mockClear();
    const event = vi.mocked(EventStream).mock.lastCall?.[0].handlers.event;
    const joined = { cursor: "dbs_test.3.tag", seq: 3, at: 3, actor: null, actor_name: "admin",
      kind: "member_joined", board: board.id, data: { agent: { id: "agt_self" } } };
    event?.(joined);
    await vi.advanceTimersByTimeAsync(0);
    expect(collect).not.toHaveBeenCalled();
    missing.clear();
    rpc.mockResolvedValueOnce({ board, cursor: joined.cursor });
    event?.(joined);
    await vi.advanceTimersByTimeAsync(0);
    expect(collect).toHaveBeenCalledExactlyOnceWith([board]);
  } finally {
    stream.dispose();
  }
});

it("offers a hosted membership retry while admin proof is unknown", () => {
  const { stream, entries, client } = hostedStream(undefined, 1);
  try {
    const entry = entries.get("brd_0")!;
    MultiBoardItemPanel({
      client, identity: "signed-in", entry, stream, streamState: () => "live", state: createMultiBoardPanelState(client),
      number: 1, mount: 0, kind: "task", slug: () => "board", boardSlug: () => undefined,
      agents: () => [], presence: null, notify: vi.fn(), relocate: vi.fn(), close: vi.fn(),
      deleted: vi.fn(), remount: vi.fn(), onUnauthorized: vi.fn(),
    });
    const props = vi.mocked(ItemPanel).mock.lastCall?.[0];
    expect(props?.admin?.()).toBe(false);
    expect(props).toHaveProperty("membershipFailed", true);
    expect(props).toHaveProperty("retryMembership", expect.any(Function));
    props?.retryMembership?.();
    expect(entry.controller.retryMembership).toHaveBeenCalledOnce();
  } finally {
    stream.dispose();
  }
});

it("gives the item panel title search only with item.title_search and find_items together", () => {
  const { stream, entries, client } = hostedStream(undefined, 1);
  try {
    const entry = entries.get("brd_0")!;
    const mounted = (methods: string[]) => {
      const withManifest = { ...client, manifest: { features: ["item.title_search"], methods } } as unknown as ApiClient;
      MultiBoardItemPanel({
        client: withManifest, identity: "signed-in", entry, stream, streamState: () => "live", state: createMultiBoardPanelState(withManifest),
        number: 1, mount: 0, kind: "task", slug: () => "board", boardSlug: () => undefined,
        agents: () => [], presence: null, notify: vi.fn(), relocate: vi.fn(), close: vi.fn(),
        deleted: vi.fn(), remount: vi.fn(), onUnauthorized: vi.fn(),
      });
      return vi.mocked(ItemPanel).mock.lastCall?.[0];
    };
    // The feature alone is not enough: the pickers then take typed references only.
    const without = mounted(["get_item"]);
    expect(without?.features).toContain("item.title_search");
    expect(without?.titleSearch).toBe(false);
    expect(mounted(["get_item", "find_items"])?.titleSearch).toBe(true);
  } finally {
    stream.dispose();
  }
});

it("paces scoped probes of a suspended board outside inventory", async () => {
  vi.useFakeTimers();
  const { stream, rpc } = hostedStream(undefined, 1);
  try {
    await vi.advanceTimersByTimeAsync(150_000);
    const checks = rpc.mock.calls.filter(([method]) => method === "get_board");
    expect(checks.length).toBeGreaterThan(0);
    expect(checks.length).toBeLessThan(5);
  } finally {
    stream.dispose();
  }
});

it("prunes suspended omitted entries except the mounted panel's board", async () => {
  vi.useFakeTimers();
  const { stream, entries, missing } = hostedStream(undefined, 3);
  try {
    missing.add("brd_1");
    await vi.advanceTimersByTimeAsync(15_000);
    const kept = entries.get("brd_0");
    const drop = vi.fn();
    stream.pruneUnavailable(kept, drop);
    expect(drop).toHaveBeenCalledExactlyOnceWith(entries.get("brd_1"));
  } finally {
    stream.dispose();
  }
});

it("names every ready board when the filter explicitly selects them all", () => {
  const loading = vi.fn(() => 1);
  const reset = vi.fn();
  expect(pagingReady(false, loading)).toBe(true);
  expect(loading).not.toHaveBeenCalled();
  expect(resetOnEverySnapshot(false, reset)).toBe(reset);
  const ready = new Set(["brd_alpha", "brd_beta"]);
  expect(pageBoardIds(ready, ready.size, true)).toEqual([...ready]);
  expect(pageBoardIds(ready, ready.size, false)).toBeUndefined();
  expect(pageBoardIds(ready, ready.size + 1, false)).toEqual([...ready]);
  const overLimit = new Set(Array.from({ length: 201 }, (_, i) => `brd_${i}`));
  expect(pageBoardIds(overLimit, overLimit.size, true)).toBeUndefined();
});

it("loads selected favorites while another board retries its snapshot", () => {
  const pending = new Set(["brd_slow"]);
  expect(favoritesLoading(pending, ["brd_ready"])).toBe(false);
  expect(favoritesLoading(pending, ["brd_ready", "brd_slow"])).toBe(true);
  expect(favoritesLoading(pending, [])).toBe(false);
  expect(favoritesLoading(pending)).toBe(true);
});

it("waits for all local snapshots before paging without a board filter", () => {
  const reset = vi.fn();
  const [loading, setLoading] = createSignal(2);
  const ready = new Set(["brd_alpha"]);
  expect.soft(pagingReady(true, loading)).toBe(false);
  setLoading(1);
  expect.soft(pagingReady(true, loading)).toBe(false);
  expect.soft(resetOnEverySnapshot(true, reset)).toBeUndefined();
  setLoading(0);
  expect(pagingReady(true, loading)).toBe(true);
  expect.soft(pageBoardIds(ready, 2, false, true)).toBeUndefined();
  expect(pageBoardIds(ready, 2, true, true)).toEqual([...ready]);
  expect(pageBoardIds(ready, 1, true, true)).toBeUndefined();
});

it("falls back to client filtering when an explicit board subset exceeds 200 boards", () => {
  const exact200 = new Set(Array.from({ length: 200 }, (_, i) => `brd_${i}`));
  expect(filterBoardScope(exact200, 205, true)).toEqual({ boards: [...exact200] });

  const over200 = new Set(Array.from({ length: 201 }, (_, i) => `brd_${i}`));
  // Explicit subset (>200 of 205): must return null (client fallback) rather than widening to all_boards.
  expect(filterBoardScope(over200, 205, true)).toBeNull();
  expect(filterBoardScope(over200, 205, true, true)).toBeNull();
  // All 201 readable boards selected: all_boards matches the exact set.
  expect(filterBoardScope(over200, 201, true)).toEqual({ all_boards: true });
  expect(filterBoardScope(over200, 201, false)).toEqual({ all_boards: true });
});

it("observes a self-granted board discovered through the client", async () => {
  const board = { id: "brd_granted", slug: "granted", name: "Granted" };
  vi.stubGlobal("fetch", vi.fn(async (_url: string, init?: RequestInit) => {
    const { method } = JSON.parse(String(init?.body)) as { method: string };
    const result = method === "get_board" ? { board, cursor: "dbs_test.2.tag" } : { items: [], cursor: "dbs_test.1.tag" };
    return new Response(JSON.stringify({ ok: true, result }), { status: 200 });
  }));
  const { ApiClient } = await import("../api/client");
  const client = new ApiClient("bat_test");
  client.agent = { id: "agt_self" } as ApiClient["agent"];
  client.manifest = { features: ["board.join_requires_grant"] } as ApiClient["manifest"];
  client.shownBoards = new Set();
  const entries = new Map<string, BoardEntry>([["brd_0", {
    id: "brd_0",
    controller: { onReloaded: () => () => {}, store: { cursor: "dbs_test.1.tag", lastSeq: 1, boardUnavailable: false }, applyEvent: vi.fn(), isDisposed: false, reset: vi.fn(async () => {}) },
    view: { board: vi.fn() },
  } as unknown as BoardEntry]]);
  const collect = vi.fn();
  const stream = new MultiBoardStream({
    client, entries, presence: null, hasInbox: false, poll: true,
    onState: vi.fn(), onUnauthorized: vi.fn(), onEvent: vi.fn(), onBoards: collect,
  });
  try {
    stream.queueRestart();
    await Promise.resolve();
    const event = vi.mocked(EventStream).mock.lastCall?.[0].handlers.event;
    event?.({
      cursor: "dbs_test.2.tag", seq: 2, at: 2, actor: null, actor_name: "admin",
      kind: "member_joined", board: board.id, data: { agent: { id: "agt_self" } },
    } as never);
    await vi.waitFor(() => expect(collect).toHaveBeenCalledExactlyOnceWith([board]));
    expect(client.shownBoards.has(board.id)).toBe(true);
  } finally {
    stream.dispose();
    vi.unstubAllGlobals();
  }
});

it("observes the boards that the timed grant check offers", async () => {
  vi.useFakeTimers();
  const boards = [{ id: "brd_0", slug: "open", name: "Open" }, { id: "brd_timed", slug: "timed", name: "Timed" }];
  vi.stubGlobal("fetch", vi.fn(async (_url: string, init?: RequestInit) => {
    const { method } = JSON.parse(String(init?.body)) as { method: string };
    const result = method === "list_boards" ? { items: boards } : { items: [], events: [], cursor: "dbs_test.1.tag" };
    return new Response(JSON.stringify({ ok: true, result }), { status: 200 });
  }));
  const { ApiClient } = await import("../api/client");
  const client = new ApiClient("bat_test");
  client.agent = { id: "agt_self" } as ApiClient["agent"];
  client.manifest = { features: ["board.join_requires_grant"] } as ApiClient["manifest"];
  client.shownBoards = new Set();
  const entries = new Map<string, BoardEntry>([["brd_0", {
    id: "brd_0",
    controller: { onReloaded: () => () => {}, store: { cursor: "dbs_test.1.tag", lastSeq: 1, boardUnavailable: false }, applyEvent: vi.fn(), isDisposed: false, reset: vi.fn(async () => {}), load: vi.fn(async () => {}) },
    view: { board: vi.fn() },
  } as unknown as BoardEntry]]);
  const collect = vi.fn();
  const stream = new MultiBoardStream({
    client, entries, presence: null, hasInbox: false, poll: true,
    onState: vi.fn(), onUnauthorized: vi.fn(), onEvent: vi.fn(), onBoards: collect,
  });
  try {
    stream.queueRestart();
    await vi.advanceTimersByTimeAsync(15_000);
    expect(collect).toHaveBeenCalledWith(boards);
    expect([...client.shownBoards]).toContain("brd_timed");
  } finally {
    stream.dispose();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  }
});
