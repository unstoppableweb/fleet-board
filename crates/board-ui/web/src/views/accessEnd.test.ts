// What the views keep, show and send when access ends (`store/access.ts`).
import { createRoot, createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ApiClient } from "../api/client";
import type { ItemCard, Rpc } from "../api/types";
import { Access } from "../store/access";
import { ItemController, type AttachmentTransport } from "../store/itemController";
import { sendQuickReply, waitIdentity } from "../store/quickReply";
import { boardResource } from "./BoardPicker";
import { rememberUntilEnd } from "./findMemory";
import type { FindMemory } from "./FindPr";
import { favoritePanel } from "./UnifiedView";
import { pick, shown } from "./properties/queue";
import { createLabel, type PropertyTarget } from "./properties/target";
import { createReadKey } from "./readKey";
import { keptThreadUi, type ThreadEnv, type ThreadUi } from "./threadRoot";
import { payOwed } from "./Threads";

vi.hoisted(() => {
  // The views' modules register DOM listeners as they load; nothing here renders.
  const target = { addEventListener() {}, removeEventListener() {} };
  Object.assign(globalThis, { window: { ...target, document: target } });
});

afterEach(() => vi.useRealTimers());

/** An RPC of one client, answering with `answer`. */
function rpcOf(access: Access, answer: (method: string) => unknown = () => ({})): Rpc {
  return Object.assign(vi.fn(async (method: string) => answer(method)), { access }) as unknown as Rpc;
}

const settled = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0));

describe("a view of read data", () => {
  function gate(access = new Access()) {
    const [reads, setReads] = createSignal(0);
    const ended: (string | undefined)[] = [];
    const root = createRoot((dispose) => ({ dispose, key: createReadKey(access, () => "brd_a", reads, (named) => ended.push(named)) }));
    return { ...root, access, ended, read: () => setReads(reads() + 1) };
  }

  it("shows nothing from an end that names no board until it is read again, then is built anew", () => {
    const view = gate();
    const first = view.key();
    expect(first).toBeGreaterThan(0);
    view.read();
    expect(view.key()).toBe(first);
    view.access.end();
    expect(view.key()).toBe(0);
    view.read();
    expect(view.key()).toBeGreaterThan(first);
    expect(view.ended).toEqual([undefined]);
    view.dispose();
  });

  it("follows an end of its own board only, and is built anew after each", () => {
    const view = gate();
    const first = view.key();
    view.access.end("brd_other");
    expect(view.key()).toBe(first);
    view.access.end("brd_a");
    expect(view.key()).toBe(0);
    view.read();
    const second = view.key();
    view.access.end("brd_a");
    view.read();
    expect(view.key()).toBeGreaterThan(second);
    view.dispose();
  });

  it("hears its own client only", () => {
    const view = gate();
    const first = view.key();
    new Access().end("brd_a");
    expect(view.key()).toBe(first);
    view.dispose();
  });
});

it("remembered PR results last until the next access end, also while the menu is closed", () => {
  const access = new Access();
  const memory: FindMemory = { query: "o/r#1" };
  const results = { phase: "done" as const, rows: [], selector: { repo: "o/r" } };

  rememberUntilEnd(memory, access)(results);
  expect(memory.state).toEqual(results);
  access.end();
  expect(memory).toEqual({ query: "o/r#1" });

  const close = rememberUntilEnd(memory, access);
  access.end("brd_a");
  close(results);
  expect(memory.state).toEqual({ phase: "idle" });
});

/** A thread of the panel with two files owed to a reply, and uploads that wait for the test. */
function owedThread(access: Access, key: string) {
  const uploads: (() => void)[] = [];
  const sent: string[] = [];
  const controller = {
    rpc: rpcOf(access),
    isDisposed: false,
    uploadAttachments: vi.fn(([file]: { name: string }[]) => new Promise((resolve) => {
      sent.push(file!.name);
      uploads.push(() => resolve({ attached: [], failed: [] }));
    })),
  };
  const env = { controller, frozen: () => false, attach: { setNotice: vi.fn(), handled: vi.fn() } } as unknown as ThreadEnv;
  const ui = keptThreadUi(`agt_a\nstore\ntsk_1\n${key}`, "brd_a");
  const owe = (...names: string[]) => ui.owed.push({ reply: "cmt_2", files: names.map((name) => ({ file: new File(["x"], name), key: name })) });
  const answer = async () => {
    uploads.shift()?.();
    await settled();
  };
  return { env, ui, owe, sent, answer };
}

describe("files owed to a reply", () => {
  it.each([["a board's", "brd_a"], ["an unnamed", undefined]])("sends no further file after %s end", async (_name, board) => {
    const access = new Access(() => "agt_a");
    const thread = owedThread(access, `root_${String(board)}`);
    thread.owe("first", "second");
    const paid = payOwed(thread.env, thread.ui);
    access.end(board);
    await thread.answer();
    await paid;
    expect(thread.sent).toEqual(["first"]);
    // An unnamed end keeps what the person chose; a known loss of the board drops it.
    expect(thread.ui.owed.flatMap((owed) => owed.files.map((file) => file.key))).toEqual(board ? [] : ["second"]);
  });

  it("starts clean for an action taken after access is confirmed again", async () => {
    const access = new Access(() => "agt_a");
    const thread = owedThread(access, "root_again");
    access.end("brd_a");
    const again: ThreadUi = keptThreadUi("agt_a\nstore\ntsk_1\nroot_again", "brd_a");
    again.setDraft("typed after");
    thread.owe("later");
    const paid = payOwed(thread.env, thread.ui);
    await thread.answer();
    await paid;
    expect(thread.sent).toEqual(["later"]);
    expect(again.draft()).toBe("typed after");
  });
});

it("a batch of attachments sends no further file after an access end", async () => {
  const access = new Access();
  const item = { id: "tsk_1", board_id: "brd_a", kind: "task", number: 1, version: 1, title: "t", comment_count: 0 };
  const rpc = rpcOf(access, () => ({ item, cursor: "dbs_a.1.x", items: [], task_statuses: [], project_statuses: [] }));
  const sent: string[] = [];
  const upload = vi.fn(async (meta: { name: string }) => {
    sent.push(meta.name);
    access.end();
    return { attachment: { id: "att_1" }, replayed: false, cursor: "dbs_a.2.x" };
  });
  const controller = new ItemController(rpc, "demo#1", "brd_a", { attachments: { upload } as unknown as AttachmentTransport });
  await controller.load();
  const outcome = await controller.uploadAttachments([{ name: "first", blob: new Blob() }, { name: "second", blob: new Blob() }]);
  expect(sent).toEqual(["first"]);
  expect(outcome.failed.map((failed) => failed.name)).toEqual(["second"]);
  controller.dispose();
});

it("a grouped label sends none of its later requests after an access end", async () => {
  const access = new Access(() => "agt_a");
  const calls: string[] = [];
  const card = { id: "tsk_7", board_id: "brd_a", version: 1 } as unknown as ItemCard;
  const write = { labels: vi.fn(async () => card) };
  const rpc = rpcOf(access, (method) => {
    calls.push(method);
    access.end("brd_a");
    return { label: { id: "lbl_1", name: "Area" } };
  });
  const target = { id: "tsk_7", self: "agt_a", boardId: "brd_a", rpc, card: () => card, labels: () => [], write, report: vi.fn(), notify: vi.fn() } as unknown as PropertyTarget;
  await createRoot(async (dispose) => {
    await expect(pick(target, "labels", (version, fresh, stopped) => createLabel(target, { group: "Area", name: "Web" }, version, fresh, stopped))).resolves.toBe(false);
    dispose();
  });
  expect(calls).toEqual(["create_label"]);
  expect(write.labels).not.toHaveBeenCalled();
});

it("a queued pick is not sent after an access end", async () => {
  const access = new Access(() => "agt_a");
  const card = { id: "tsk_8", board_id: "brd_a", version: 1, priority: "none" } as unknown as ItemCard;
  const target = { id: "tsk_8", self: "agt_a", boardId: "brd_a", rpc: rpcOf(access), card: () => card, report: vi.fn(), notify: vi.fn() } as unknown as PropertyTarget;
  const send = vi.fn(async () => undefined);
  await createRoot(async (dispose) => {
    const done = pick(target, "priority", send, "high");
    access.end();
    await expect(done).resolves.toBe(false);
    expect(shown(target, "priority")).toBe("none");
    dispose();
  });
  expect(send).not.toHaveBeenCalled();
});

it("a quick reply is not posted after an access end", async () => {
  const access = new Access();
  const card = { id: "tsk_1", version: 1, waiting_on: { id: "agt_a" } } as unknown as ItemCard;
  const addComment = vi.fn(async () => ({}));
  const controller = {
    rpc: rpcOf(access),
    timeline: 0,
    store: { card },
    repull: vi.fn(async () => {
      access.end();
      return card;
    }),
    addComment,
  } as unknown as ItemController;
  const draft = { wait: waitIdentity(card), text: "yes", key: { sent: () => ({ key: "k", params: 1 }), settle: vi.fn() } };
  await expect(sendQuickReply(controller, draft as never, "agt_a", ["comment.if_version"])).rejects.toThrow();
  expect(addComment).not.toHaveBeenCalled();
});

it("a wrapped rpc carries its client's signal", () => {
  const access = new Access();
  const wrapped = favoritePanel(rpcOf(access), "demo#1", () => undefined, () => undefined);
  expect(wrapped.rpc.access).toBe(access);
});

describe("the end of one client's access", () => {
  it("leaves another client's kept drafts and listeners", () => {
    const current = new Access(() => "agt_b");
    const retired = new Access(() => "agt_a");
    const heard = vi.fn();
    current.onEnd(heard);
    const ui = keptThreadUi("agt_b\nstore\ntsk_1\nroot_b", "brd_a");
    ui.setDraft("typed");
    retired.end("brd_a");
    expect(heard).not.toHaveBeenCalled();
    expect(ui.draft()).toBe("typed");
  });

  it("leaves another client's board list", async () => {
    let listed = [{ id: "brd_a" }];
    const access = new Access();
    const client = { access, rpc: rpcOf(access, () => ({ items: listed })), manifest: { features: [] } } as unknown as ApiClient;
    const inventory = createRoot((dispose) => ({ dispose, ...boardResource({ client, inbox: null, onUnauthorized: () => undefined }) }));
    await settled();
    new Access().end("brd_a");
    // This client's own ends from here on: its list still holds the board, so the next scan ends it.
    const ends: (string | undefined)[] = [];
    access.onEnd((board) => ends.push(board));
    listed = [];
    inventory.reload();
    await settled();
    expect(ends).toEqual(["brd_a"]);
    inventory.dispose();
  });
});
