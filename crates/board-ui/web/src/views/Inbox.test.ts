import { createRoot } from "solid-js";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { setAccessEndView, setHostedRpc } from "../accessEnd";
import type { ApiClient } from "../api/client";
import { EventStream, type StreamOptions } from "../api/sse";
import type { InboxEventEnvelope } from "../api/types";
import { createInbox } from "./Inbox";

vi.mock("solid-js/web", async (importOriginal) => ({
  ...await importOriginal<typeof import("solid-js/web")>(),
  delegateEvents: vi.fn(),
}));
vi.mock("../api/sse", () => ({ EventStream: vi.fn(class { close() {} }) }));

const closePage = vi.fn();
const disposers: (() => void)[] = [];
const cursor = (seq: number) => `dbs_test.${seq}.tag`;
const flush = async () => {
  await vi.advanceTimersByTimeAsync(0);
  await vi.dynamicImportSettled();
};

function mount(rpc: ApiClient["rpc"], accessSignals = true) {
  const client = { rpc, manifest: { events: accessSignals ? ["board_access_ended"] : [] } } as ApiClient;
  setHostedRpc(rpc, accessSignals);
  return createRoot((dispose) => {
    disposers.push(dispose);
    return createInbox(client, vi.fn());
  });
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("sessionStorage", {});
  setAccessEndView(closePage);
});

afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose();
  setHostedRpc();
  vi.clearAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it("an on-time first inbox cursor does not compare the board list", async () => {
  let answer!: (page: unknown) => void;
  const pending = new Promise((resolve) => { answer = resolve; });
  const rpc = vi.fn(async (method) => method === "list_inbox" ? pending : { items: [], unread: 0 });
  const inbox = mount(rpc as ApiClient["rpc"], false);
  expect(inbox.ready()).toBe(true);
  inbox.observeBoard?.(crypto.randomUUID());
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
    return { unread: 0 };
  });
  const inbox = mount(rpc as ApiClient["rpc"]);
  await flush();
  inbox.observeBoard?.(shown.id);
  for (const snapshot of [3, 5]) {
    seq = snapshot;
    const [options] = vi.mocked(EventStream).mock.calls.at(-1)! as unknown as [StreamOptions<InboxEventEnvelope>];
    options.handlers.event({
      cursor: cursor(seq - 1), seq: seq - 1, at: 1, kind: "message_received",
      data: { message: { id: crypto.randomUUID(), created_at: 1, topic: "overflow" } },
    });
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
    inbox.observeBoard?.(crypto.randomUUID());
    if (outcome === "error") void inbox.controller.loadMore();
    answer({ items: [], cursor: cursor(3), next: "next" });
    const clears = closePage.mock.calls.length;
    await flush();
    expect(closePage).toHaveBeenCalledTimes(clears + 1);
    disposers.pop()?.();
    vi.clearAllTimers();
  }
});
