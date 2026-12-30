import { createItem, setPriority } from "./boardWrites";
import { describe, expect, it, vi } from "vitest";
import type {
  Board,
  BoardView,
  Cursor,
  EventEnvelope,
  ItemCard,
  ItemId,
  ItemKind,
  Label,
  MethodName,
  Paged,
  ParamsOf,
  RequestMeta,
  Rpc,
  Status,
  StatusId,
} from "../api/types";
import { BoardController, PAGE_RETRIES, type ControllerOptions } from "./controller";
import { BoardStore, provisionalRank } from "./board";
import { PRESENCE_BATCH, PresenceCache } from "./presence";
import { StatusSets } from "./statuses";
import { MembersList } from "./members";
import { AliasList } from "./aliases";
import type { Presence, PresenceFrame, PresenceResult } from "../api/types";
import type { CardFilters } from "../filters";
import { BoardFilterController, filtersToServerText } from "./boardFilter";

const boardA = "dbs_a";
const boardB = "dbs_b";
const boardId = "brd_board";
const todo = "sts_todo" as StatusId;
const doing = "sts_doing" as StatusId;

interface PendingCall {
  method: MethodName;
  params: unknown;
  signal: AbortSignal | undefined;
  meta: RequestMeta | undefined;
  resolve: (value: unknown) => void;
  reject: (error: unknown) => void;
}

function deferredRpc(): { rpc: Rpc; calls: PendingCall[]; resolve: (method: MethodName, value: unknown, index?: number) => void; reject: (method: MethodName, error: unknown, index?: number) => void } {
  const calls: PendingCall[] = [];
  const rpc: Rpc = <M extends MethodName>(method: M, params: ParamsOf<M>, signal?: AbortSignal, meta?: RequestMeta) =>
    new Promise((resolve, reject) => {
      calls.push({
        method,
        params,
        signal,
        meta,
        resolve: (value) => resolve(value as Awaited<ReturnType<Rpc>>),
        reject,
      });
    }) as ReturnType<Rpc>;
  const take = (method: MethodName, index: number): PendingCall => {
    const matches = calls.filter((call) => call.method === method);
    const call = matches[index];
    if (call === undefined) throw new Error(`missing ${method} call at ${index}`);
    const at = calls.indexOf(call);
    calls.splice(at, 1);
    return call;
  };
  return {
    rpc,
    calls,
    resolve: (method, value, index = 0) => take(method, index).resolve(value),
    reject: (method, error, index = 0) => take(method, index).reject(error),
  };
}

function cursor(board: string, seq: number): Cursor {
  return `${board}.${seq}.test`;
}

const board: Board = {
  id: boardId,
  slug: "demo",
  name: "Demo",
  instructions: "Claim before editing.",
  instructions_version: 1,
  version: 1,
  created_by: { id: "agt_test", name: "test" },
  created_at: 1,
  updated_at: 1,
};

function status(id: StatusId, position: number, kind: ItemKind = "task"): Status {
  return { id, board_id: boardId, kind, name: id, category: "active", position };
}

function card(id: string, statusId: StatusId, rank: string, version = 1, patch: Partial<ItemCard> = {}): ItemCard {
  const kind: ItemKind = id.startsWith("prj_") ? "project" : "task";
  return {
    id: id as ItemId,
    board_id: boardId,
    kind,
    number: Number(id.replace(/\D/g, "")) || 1,
    title: id,
    status_id: statusId,
    rank,
    subscriber_count: 0,
    priority: "none",
    version,
    comment_count: 0,
    ...(kind === "task" ? { child_count: 0 } : { task_count: 0, open_task_count: 0 }),
    created_at: 1,
    updated_at: 1,
    status_changed_at: 1,
    created_by: { id: "agt_test", name: "test" },
    ...patch,
  };
}

function label(id: string, name: string, version = 1, patch: Partial<Label> = {}): Label {
  return {
    id,
    board_id: boardId,
    name,
    applies_to: "any",
    created_by: { id: "agt_test", name: "test" },
    created_at: 1,
    updated_at: 1,
    version,
    ...patch,
  };
}

function snapshot(
  store: string,
  seq: number,
  columns: Array<{ status: Status; items?: ItemCard[]; total: number; next?: string }>,
  labels?: Label[],
): BoardView {
  return {
    board,
    cursor: cursor(store, seq),
    columns: columns.map((column) => ({
      status: column.status,
      items: column.items ?? [],
      total: column.total,
      ...(column.next === undefined ? {} : { next: column.next }),
    })),
    ...(labels === undefined ? {} : { labels }),
  };
}

function event(store: string, seq: number, kind: string, data: unknown, onBoard = boardId): EventEnvelope {
  return { cursor: cursor(store, seq), seq, at: seq, actor: "agt_test", actor_name: "test", board: onBoard, kind, data };
}

function page(board: string, seq: number, items: ItemCard[], next?: string): Paged<ItemCard> {
  return { items, cursor: cursor(board, seq), ...(next === undefined ? {} : { next }) };
}

async function loadedController(
  fake: ReturnType<typeof deferredRpc>,
  initial: BoardView,
  options: ControllerOptions = {},
): Promise<BoardController> {
  const controller = new BoardController(fake.rpc, "demo", options);
  const loading = controller.load();
  fake.resolve("get_board_view", initial);
  await loading;
  return controller;
}

describe("BoardController reconciliation", () => {
  it("keeps scoped dependency counts until a dependency update reloads them", async () => {
    const fake = deferredRpc();
    const task = card("tsk_1", todo, "a0", 1, { dep_count: 2, open_deps: 1 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [task], total: 1 },
    ]));
    const item = card(task.id, todo, "a0", 2, { title: "Renamed" });
    const data = { item, dependency_counts_omitted: true };
    controller.applyEvent(event(boardA, 2, "item_updated", { ...data, fields: ["title"] }));
    expect(controller.store.card(task.id)).toMatchObject({ title: "Renamed", dep_count: 2, open_deps: 1 });
    expect(controller.store.applyEvent(event(boardA, 3, "item_updated", {
      ...data, item: { ...item, version: 3, open_deps: 0 }, fields: ["dependencies"],
    })).reload).toBe(true);
    expect(controller.store.card(task.id)?.open_deps).toBe(0);
  });

  it.each(["item_created", "item_board_changed", "item_moved", "item_updated"])(
    "reads a partial %s card before displaying it",
    async (kind) => {
      const fake = deferredRpc();
      const task = card("tsk_partial", todo, "a0", 1, { status_category: "active" });
      const controller = await loadedController(fake, snapshot(boardA, 1, [
        { status: status(todo, 0), items: [], total: 0 },
      ]));
      controller.applyEvent(event(boardA, 2, kind, { item: task, dependency_counts_omitted: true }));
      expect(controller.store.card(task.id)).toBeUndefined();
      fake.resolve("get_item", { item: { ...task, dep_count: 1, open_deps: 1 }, cursor: cursor(boardA, 2) });
      await Promise.resolve();
      expect(controller.store.card(task.id)?.open_deps).toBe(1);
    },
  );

  it("refreshes scoped dependency counts at an unchanged item version", async () => {
    const fake = deferredRpc();
    const task = card("tsk_recount", todo, "a0", 1, { dep_count: 1, open_deps: 1 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [task], total: 1 },
    ]));
    controller.applyEvent(event(boardA, 2, "item_updated", {
      item: card(task.id, todo, "a0"), fields: [], dependency_counts_omitted: true,
      dependency_recount_boards: ["brd_other"],
    }));
    fake.resolve("get_item", { item: { ...task, open_deps: 0 }, cursor: cursor(boardA, 2) });
    await Promise.resolve();
    expect(controller.store.card(task.id)).toMatchObject({ version: 1, open_deps: 0 });
  });

  it("refreshes an unloaded card before accepting a page older than its recount", async () => {
    const fake = deferredRpc();
    const task = card("tsk_recount", todo, "a0", 1, { dep_count: 1, open_deps: 1 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [], total: 1, next: "more" },
    ]));
    const loading = controller.loadMore(todo);
    controller.applyEvent(event(boardA, 3, "item_updated", {
      item: card(task.id, todo, "a0"), fields: [], dependency_counts_omitted: true,
      dependency_recount_boards: ["brd_other"],
    }));
    fake.resolve("list_items", page(boardA, 2, [task]));
    await loading;
    expect(controller.store.card(task.id)).toBeUndefined();
    fake.resolve("get_item", { item: { ...task, open_deps: 0 }, cursor: cursor(boardA, 3) });
    await Promise.resolve();
    expect(controller.store.card(task.id)?.open_deps).toBe(0);
  });

  it("accepts scoped counts read before a newer event omitted them", async () => {
    const fake = deferredRpc();
    const task = card("tsk_recount", todo, "a0", 1, { dep_count: 1, open_deps: 1 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [task], total: 1 },
    ]));
    controller.applyEvent(event(boardA, 3, "item_updated", {
      item: card(task.id, todo, "a0", 2), fields: ["title"], dependency_counts_omitted: true,
    }));
    controller.store.applyFetchedItem({ ...task, open_deps: 0 }, cursor(boardA, 2));
    expect(controller.store.card(task.id)).toMatchObject({ version: 2, open_deps: 0 });
  });

  it("keeps cleared dependency counts when an older list page arrives", async () => {
    const fake = deferredRpc();
    const task = card("tsk_clear", todo, "a0", 1, { dep_count: 1, open_deps: 1 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [task], total: 1, next: "more" },
    ]));
    const loading = controller.loadMore(todo);
    controller.store.applyFetchedItem(card(task.id, todo, "a0", 2), cursor(boardA, 3));
    fake.resolve("list_items", page(boardA, 2, [task]));
    await loading;
    expect(controller.store.card(task.id)?.dep_count).toBeUndefined();
    expect(controller.store.card(task.id)?.open_deps).toBeUndefined();
  });

  it("refreshes the board after a transient read failure for a partial arrival", async () => {
    const fake = deferredRpc();
    const task = card("tsk_arrival", todo, "a0");
    const initial = snapshot(boardA, 1, [{ status: status(todo, 0), items: [], total: 0 }]);
    const controller = await loadedController(fake, initial);
    controller.applyEvent(event(boardA, 2, "item_created", { item: task, dependency_counts_omitted: true }));
    fake.reject("get_item", { code: "unavailable" });
    await Promise.resolve();
    fake.resolve("get_board_view", snapshot(boardA, 2, [
      { status: status(todo, 0), items: [{ ...task, dep_count: 1, open_deps: 1 }], total: 1 },
    ]));
    await Promise.resolve();
    expect(controller.store.card(task.id)?.open_deps).toBe(1);
  });

  it("does not resurrect a task from a page delayed past task_deleted or change totals from that page", async () => {
    const fake = deferredRpc();
    const doomed = card("tsk_2", todo, "a1");
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 2, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));

    const loading = controller.loadMore(todo);
    controller.applyEvent(event(boardA, 2, "item_deleted", { item_id: doomed.id, status_id: todo, version: 1 }));
    expect(controller.store.total(todo)).toBe(1);
    fake.resolve("list_items", page(boardA, 1, [doomed]));
    await loading;

    expect(controller.store.card(doomed.id)).toBeUndefined();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    expect(controller.store.total(todo)).toBe(1);
  });

  it("keeps a newer moved placement when an older source page resolves", async () => {
    const fake = deferredRpc();
    const old = card("tsk_4", todo, "a1", 1);
    const moved = card("tsk_4", doing, "a0", 2);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 2, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));

    const loading = controller.loadMore(todo);
    controller.applyEvent(event(boardA, 2, "item_moved", { item: moved, from_status: todo, reason: "move" }));
    fake.resolve("list_items", page(boardA, 1, [old]));
    await loading;

    expect(controller.store.card(old.id)?.status_id).toBe(doing);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    expect(controller.store.columnIds(doing)).toEqual([old.id]);
    expect(controller.store.total(todo)).toBe(1);
    expect(controller.store.total(doing)).toBe(1);
  });

  it("counts a move event once when the page already holds its newer card version", async () => {
    const fake = deferredRpc();
    const moved = card("tsk_8", doing, "a0", 3);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), total: 1 },
      { status: status(doing, 1), total: 0, next: "more" },
    ]));

    const loading = controller.loadMore(doing);
    fake.resolve("list_items", page(boardA, 2, [moved]));
    await loading;
    expect(controller.store.total(todo)).toBe(1);
    expect(controller.store.total(doing)).toBe(0);

    controller.applyEvent(event(boardA, 2, "item_moved", { item: moved, from_status: todo, reason: "move" }));
    expect(controller.store.card(moved.id)?.version).toBe(3);
    expect(controller.store.columnIds(doing)).toEqual([moved.id]);
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(1);
  });

  it("uses counter events for an unloaded card when a delayed page arrives, and ignores older counters", async () => {
    const fake = deferredRpc();
    const stale = card("tsk_11", todo, "a1", 1, { comment_count: 1, child_count: 0 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), total: 1, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));

    const loading = controller.loadMore(todo);
    controller.applyEvent(event(boardA, 2, "comment_added", {
      comment: { item_id: stale.id }, comment_count: 4,
    }));
    controller.applyEvent(event(boardA, 3, "item_counters", {
      item_id: stale.id, comment_count: 5, child_count: 7,
    }));
    fake.resolve("list_items", page(boardA, 1, [stale]));
    await loading;

    expect(controller.store.card(stale.id)?.comment_count).toBe(5);
    expect(controller.store.card(stale.id)?.child_count).toBe(7);
    controller.applyEvent(event(boardA, 2, "comment_added", {
      comment: { item_id: stale.id }, comment_count: 2,
    }));
    expect(controller.store.card(stale.id)?.comment_count).toBe(5);
  });

  it("applies open_child_count by seq, for an unloaded card too, and never makes it up when absent", async () => {
    const fake = deferredRpc();
    const held = card("tsk_15", todo, "a0", 1, { child_count: 3, open_child_count: 2 });
    const bare = card("tsk_16", todo, "a1", 1, { child_count: 2 });
    const later = card("tsk_17", todo, "a2", 1, { child_count: 0, open_child_count: 0 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [held, bare], total: 3, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    // A held card: the newer event wins, a late older one changes nothing, and version stays.
    controller.applyEvent(event(boardA, 12, "item_counters", { item_id: held.id, comment_count: 0, child_count: 3, open_child_count: 1 }));
    controller.applyEvent(event(boardA, 11, "item_counters", { item_id: held.id, comment_count: 0, child_count: 3, open_child_count: 3 }));
    expect(controller.store.card(held.id)?.open_child_count).toBe(1);
    expect(controller.store.card(held.id)?.version).toBe(1);
    // Without the feature the field is absent: it stays absent, never read as zero.
    controller.applyEvent(event(boardA, 13, "item_counters", { item_id: bare.id, comment_count: 0, child_count: 4 }));
    expect(controller.store.card(bare.id)?.child_count).toBe(4);
    expect(controller.store.card(bare.id)?.open_child_count).toBeUndefined();
    // A card not loaded yet: its counter event applies when its (older) page arrives.
    const loading = controller.loadMore(todo);
    controller.applyEvent(event(boardA, 14, "item_counters", { item_id: later.id, comment_count: 0, child_count: 2, open_child_count: 1 }));
    fake.resolve("list_items", page(boardA, 1, [later]));
    await loading;
    expect(controller.store.card(later.id)?.child_count).toBe(2);
    expect(controller.store.card(later.id)?.open_child_count).toBe(1);
  });

  it("applies attachment_count from attachment events by seq, never from an older one", async () => {
    const fake = deferredRpc();
    const held = card("tsk_14", todo, "a0", 1, { attachment_count: 0 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [held], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    const file = (id: string) => ({ id, item_id: held.id, name: id, size: 1, content_type: "text/plain" });
    controller.applyEvent(event(boardA, 3, "attachment_added", { item: { ...held, attachment_count: 2 }, attachment: file("att_2") }));
    expect(controller.store.card(held.id)?.attachment_count).toBe(2);
    expect(controller.store.card(held.id)?.version).toBe(1);
    controller.applyEvent(event(boardA, 2, "attachment_added", { item: { ...held, attachment_count: 1 }, attachment: file("att_1") }));
    expect(controller.store.card(held.id)?.attachment_count).toBe(2);
    controller.applyEvent(event(boardA, 4, "attachment_removed", { item: { ...held, attachment_count: 1 }, attachment: file("att_2") }));
    expect(controller.store.card(held.id)?.attachment_count).toBe(1);
  });

  it("applies owner_activity by seq and only for the card's current owner, held or still paging", async () => {
    const fake = deferredRpc();
    const a = { id: "agt_a", name: "a" };
    const held = card("tsk_21", todo, "a0", 1, { owner: a, owner_active_at: 100 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [held], total: 2, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    const activity = (seq: number, item: string, owner: string, at: number): EventEnvelope =>
      ({ ...event(boardA, seq, "owner_activity", { item_id: item, owner: { id: owner, name: owner }, at }), item });

    controller.applyEvent(activity(2, held.id, a.id, 200));
    expect(controller.store.card(held.id)?.owner_active_at).toBe(200);
    expect(controller.store.card(held.id)?.version).toBe(1);
    // Not the card's owner (any more): ignored.
    controller.applyEvent(activity(3, held.id, "agt_b", 300));
    expect(controller.store.card(held.id)?.owner_active_at).toBe(200);

    // A page read before the event (cursor 1) does not undo it; a card still
    // paging gets an event that arrived before it, unless its page is newer.
    const loading = controller.loadMore(todo);
    controller.applyEvent(activity(4, "tsk_22", a.id, 400));
    fake.resolve("list_items", page(boardA, 1, [held, card("tsk_22", todo, "a1", 1, { owner: a, owner_active_at: 150 })]));
    await loading;
    expect(controller.store.card(held.id)?.owner_active_at).toBe(200);
    expect(controller.store.card("tsk_22")?.owner_active_at).toBe(400);
  });

  it("discards activity from an earlier assignment when the same owner returns", async () => {
    const a = { id: "agt_a", name: "a" };
    const b = { id: "agt_b", name: "b" };
    const first = card("tsk_21", todo, "a0", 1, { owner: a, owner_assigned_at: 100, owner_active_at: 150 });
    const controller = await loadedController(deferredRpc(), snapshot(boardA, 1, [
      { status: status(todo, 0), items: [first], total: 1 },
    ]));
    const second = card(first.id, todo, "a0", 2, { owner: b, owner_assigned_at: 200 });
    const returned = card(first.id, todo, "a0", 3, { owner: a, owner_assigned_at: 300 });
    controller.applyEvent(event(boardA, 2, "item_updated", { item: second, fields: ["owner"] }));
    controller.applyEvent(event(boardA, 3, "item_updated", { item: returned, fields: ["owner"] }));
    controller.applyEvent(event(boardA, 4, "item_updated", { item: first, fields: ["owner"] }));
    expect(controller.store.card(first.id)).toMatchObject({ owner: a, owner_assigned_at: 300 });
    expect(controller.store.card(first.id)?.owner_active_at).toBeUndefined();
  });

  it("merges page counter freshness even when the card version is unchanged", async () => {
    const fake = deferredRpc();
    const held = card("tsk_13", todo, "a0", 1, { comment_count: 1 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [held], total: 2, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    controller.applyEvent(event(boardA, 2, "comment_added", {
      comment: { item_id: held.id }, comment_count: 2,
    }));

    const loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 3, [card("tsk_13", todo, "a0", 1, { comment_count: 3 })]));
    await loading;
    expect(controller.store.card(held.id)?.version).toBe(1);
    expect(controller.store.card(held.id)?.comment_count).toBe(3);
  });

  it("clears tombstones and counter history after snapshot_required", async () => {
    const fake = deferredRpc();
    const original = card("tsk_15", todo, "a0", 1, { comment_count: 2, child_count: 3 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [original], total: 1, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    controller.applyEvent(event(boardA, 2, "item_deleted", { item_id: original.id, status_id: todo, version: 1 }));
    controller.applyEvent(event(boardA, 3, "item_counters", { item_id: original.id, comment_count: 99, child_count: 99 }));

    const loading = controller.loadMore(todo);
    fake.reject("list_items", { code: "snapshot_required" });
    await Promise.resolve();
    const restored = card("tsk_15", todo, "a0", 1, { comment_count: 2, child_count: 3 });
    fake.resolve("get_board_view", snapshot(boardA, 8, [
      { status: status(todo, 0), items: [restored], total: 7 },
      { status: status(doing, 1), total: 4 },
    ]));
    await loading;

    expect(controller.store.card(original.id)?.comment_count).toBe(2);
    expect(controller.store.card(original.id)?.child_count).toBe(3);
    expect(controller.store.total(todo)).toBe(7);
    expect(controller.store.total(doing)).toBe(4);
  });

  it("replaces the whole view after an event from a different store id", async () => {
    const fake = deferredRpc();
    const old = card("tsk_18", todo, "a0", 1, { comment_count: 1 });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [old], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    controller.applyEvent(event(boardA, 2, "item_deleted", { item_id: old.id, status_id: todo, version: 1 }));
    controller.applyEvent(event(boardA, 3, "item_counters", { item_id: old.id, comment_count: 90, child_count: 90 }));

    controller.applyEvent(event(boardB, 4, "unknown_future_event", {}));
    const replacement = card("tsk_18", todo, "a0", 1, { comment_count: 3, child_count: 4 });
    fake.resolve("get_board_view", snapshot(boardB, 4, [
      { status: status(todo, 0), items: [replacement], total: 9 },
      { status: status(doing, 1), total: 2 },
    ]));
    await Promise.resolve();
    await Promise.resolve();

    expect(controller.store.storeId).toBe(boardB);
    expect(controller.store.card(old.id)?.comment_count).toBe(3);
    expect(controller.store.card(old.id)?.child_count).toBe(4);
    expect(controller.store.total(todo)).toBe(9);
    expect(controller.store.total(doing)).toBe(2);
  });

  it("ignores out-of-order and duplicate events after advancing lastSeq", async () => {
    const fake = deferredRpc();
    const original = card("tsk_21", todo, "a0");
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [original], total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));

    controller.applyEvent(event(boardA, 3, "item_deleted", { item_id: original.id, status_id: todo, version: 1 }));
    controller.applyEvent(event(boardA, 2, "item_created", { item: card("tsk_22", todo, "a1") }));
    controller.applyEvent(event(boardA, 3, "item_deleted", { item_id: original.id, status_id: todo, version: 1 }));

    expect(controller.store.lastSeq).toBe(3);
    expect(controller.store.card(original.id)).toBeUndefined();
    expect(controller.store.card("tsk_22" as ItemId)).toBeUndefined();
    expect(controller.store.total(todo)).toBe(1);
  });

  it("buffers events received during get_board and applies only events after its cursor", async () => {
    const fake = deferredRpc();
    const controller = new BoardController(fake.rpc, "demo");
    const loading = controller.load();
    controller.applyEvent(event(boardA, 3, "item_created", { item: card("tsk_30", todo, "a1") }));
    controller.applyEvent(event(boardA, 2, "item_created", { item: card("tsk_29", todo, "a0") }));
    fake.resolve("get_board_view", snapshot(boardA, 2, [
      { status: status(todo, 0), total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    await loading;

    expect(controller.store.card("tsk_29" as ItemId)).toBeUndefined();
    expect(controller.store.card("tsk_30" as ItemId)?.version).toBe(1);
    expect(controller.store.total(todo)).toBe(2);
  });

  it("drops an older get_board response when a later load finishes first", async () => {
    const fake = deferredRpc();
    const controller = new BoardController(fake.rpc, "demo");
    const older = controller.load();
    const newer = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 8, [
      { status: status(todo, 0), total: 8 },
      { status: status(doing, 1), total: 0 },
    ]), 1);
    await newer;
    fake.resolve("get_board_view", snapshot(boardA, 2, [
      { status: status(todo, 0), total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));
    await older;

    expect(controller.store.cursor).toBe(cursor(boardA, 8));
    expect(controller.store.total(todo)).toBe(8);
  });

  it("drops a pre-rerank page and replaces equal-version cards from the rerank pull", async () => {
    const fake = deferredRpc();
    const initial = card("tsk_33", todo, "a0", 4);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [initial], total: 2, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]), { perStatus: 1 });

    const oldPage = controller.loadMore(todo);
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    const rerankPage = fake.calls.filter((call) => call.method === "list_items")[1];
    expect(rerankPage?.params).toMatchObject({ limit: 1, status: todo });

    fake.resolve("list_items", page(boardA, 2, [card("tsk_33", todo, "b0", 4)], "still-more"), 0);
    await oldPage;
    // The old order stays on screen, marked stale, until the re-pull lands.
    expect(controller.store.columnIds(todo)).toEqual(["tsk_33"]);
    expect(controller.store.isStale(todo)).toBe(true);
    expect(controller.store.card("tsk_33" as ItemId)?.rank).toBe("a0");

    fake.resolve("list_items", page(boardA, 2, [card("tsk_33", todo, "b0", 4)], "still-more"), 0);
    await Promise.resolve();
    await Promise.resolve();
    expect(controller.store.card("tsk_33" as ItemId)?.rank).toBe("b0");
    expect(controller.store.isStale(todo)).toBe(false);
    expect(controller.store.hasMore(todo)).toBe(true);
  });

  it("holds an event card beyond the loaded range until paging reaches it", async () => {
    const fake = deferredRpc();
    const later = card("tsk_38", todo, "z0", 2);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_37", todo, "a0")], total: 2, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    controller.applyEvent(event(boardA, 2, "item_created", { item: later }));
    expect(controller.store.card(later.id)).toBeDefined();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_37"]);

    const loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 2, [card("tsk_39", todo, "m0") ]));
    await loading;
    expect(controller.store.columnIds(todo)).toEqual(["tsk_37", "tsk_39", later.id]);
  });

  it("keeps optimistic totals correct when the RPC result arrives before the stream event", async () => {
    const fake = deferredRpc();
    const original = card("tsk_41", todo, "a0", 1);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [original], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));

    const moving = controller.move(original.id, doing, "bottom");
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(1);
    const moved = card(original.id, doing, "a0", 2);
    fake.resolve("move_item", { item: moved, created: false, cursor: cursor(boardA, 2), replayed: false });
    expect(await moving).toEqual({ ok: true });
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(1);
    // The response settles the move; only the totals overlay waits for the event.
    expect(controller.store.isPending(original.id)).toBe(false);

    controller.applyEvent(event(boardA, 2, "item_moved", { item: moved, from_status: todo, reason: "move" }));
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(1);
    expect(controller.store.isPending(original.id)).toBe(false);
  });

  it("keeps optimistic totals correct when the stream event arrives before the RPC result", async () => {
    const fake = deferredRpc();
    const original = card("tsk_45", todo, "a0", 1);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [original], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));

    const moving = controller.move(original.id, doing, "bottom");
    const moved = card(original.id, doing, "a0", 2);
    controller.applyEvent(event(boardA, 2, "item_moved", { item: moved, from_status: todo, reason: "move" }));
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(1);
    expect(controller.store.isPending(original.id)).toBe(false);
    fake.resolve("move_item", { item: moved, created: false, cursor: cursor(boardA, 2), replayed: false });
    expect(await moving).toEqual({ ok: true });
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(1);
  });

  it("creates an item once when the create answer and item_created race, in either order", async () => {
    for (const order of ["answer first", "event first"] as const) {
      const fake = deferredRpc();
      const held = card("tsk_1", todo, "b0", 1);
      const controller = await loadedController(fake, snapshot(boardA, 1, [
        { status: status(todo, 0), items: [held], total: 1 },
        { status: status(doing, 1), total: 0 },
      ]));
      const creating = createItem(controller, { title: "New work", status: todo, position: "top" }, "create-key-1");
      const call = fake.calls.find((pending) => pending.method === "create_item");
      // The view's board (by id, once loaded) and kind, and the caller's key in the request's meta.
      expect(call?.params).toEqual({ title: "New work", status: todo, position: "top", board: boardId, kind: "task" });
      expect(call?.meta).toEqual({ idempotency_key: "create-key-1" });
      const created = card("tsk_2", todo, "a0", 1, { title: "New work" });
      const answer = { item: created, created: true, cursor: cursor(boardA, 2), replayed: false };
      const createdEvent = event(boardA, 2, "item_created", { item: created });
      if (order === "event first") controller.applyEvent(createdEvent);
      fake.resolve("create_item", answer);
      const result = await creating;
      expect(result.ok && result.item.id).toBe(created.id);
      if (order === "answer first") {
        // The answer places the card (the panel opens on it); the event counts it.
        expect(controller.store.columnIds(todo)).toEqual([created.id, held.id]);
        expect(controller.store.total(todo)).toBe(1);
        controller.applyEvent(createdEvent);
      }
      // One card, counted once, whatever the order.
      expect(controller.store.columnIds(todo), order).toEqual([created.id, held.id]);
      expect(controller.store.total(todo), order).toBe(2);
      // A retry under the same key replays the same answer: nothing changes.
      const replaying = createItem(controller, { title: "New work", status: todo, position: "top" }, "create-key-1");
      fake.resolve("create_item", { ...answer, replayed: true });
      expect((await replaying).ok).toBe(true);
      expect(controller.store.columnIds(todo), order).toEqual([created.id, held.id]);
      expect(controller.store.total(todo), order).toBe(2);
    }
  });

  it("shows the join prompt when a create is refused for want of membership", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    controller.store.applyMembership(true, 1);
    const creating = createItem(controller, { title: "New work" }, "create-key-2");
    fake.reject("create_item", { code: "conflict", message: "not a member", details: { reason: "not_a_member" } });
    const result = await creating;
    expect(result.ok === false && result.notMember).toBe(true);
    expect(controller.store.member).toBe(false);
    expect(controller.store.columnIds(todo)).toEqual([]);
  });

  it("replaces an equal-version provisional rank with a successful no-op move result", async () => {
    const fake = deferredRpc();
    const original = card("tsk_48", todo, "a0", 1);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [original], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));

    const moving = controller.move(original.id, todo, "bottom");
    expect(controller.store.card(original.id)?.rank).not.toBe(original.rank);
    fake.resolve("move_item", { item: original, created: false, cursor: cursor(boardA, 1), replayed: false });
    expect(await moving).toEqual({ ok: true });
    expect(controller.store.card(original.id)?.rank).toBe(original.rank);
    expect(controller.store.isPending(original.id)).toBe(false);
    expect(controller.store.total(todo)).toBe(1);
  });

  it("reverts a conflict to the original index, restores totals, and applies get_item", async () => {
    const fake = deferredRpc();
    const first = card("tsk_51", todo, "a0");
    const moving = card("tsk_52", todo, "a1");
    const third = card("tsk_53", todo, "a2");
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [first, moving, third], total: 3 },
      { status: status(doing, 1), total: 0 },
    ]));

    const resultPromise = controller.move(moving.id, doing, "bottom");
    expect(controller.store.columnIds(todo)).toEqual([first.id, third.id]);
    expect(controller.store.total(todo)).toBe(2);
    fake.reject("move_item", { code: "conflict" });
    await Promise.resolve();
    expect(controller.store.columnIds(todo)).toEqual([first.id, moving.id, third.id]);
    expect(controller.store.total(todo)).toBe(3);
    expect(controller.store.total(doing)).toBe(0);

    const refreshed = card("tsk_52", todo, "a1", 2, { title: "server version" });
    fake.resolve("get_item", { item: refreshed, cursor: cursor(boardA, 2) });
    expect(await resultPromise).toEqual({ ok: false, conflict: true, notMember: false, error: { code: "conflict" } });
    expect(controller.store.columnIds(todo)).toEqual([first.id, moving.id, third.id]);
    expect(controller.store.card(moving.id)?.title).toBe("server version");
    expect(controller.store.total(todo)).toBe(3);
    expect(controller.store.isPending(moving.id)).toBe(false);
  });

  it("creates provisional ranks above, below, and between adjacent ranks", () => {
    const top = provisionalRank(undefined, "a0");
    const between = provisionalRank("a0", "a1");
    const bottom = provisionalRank("a1", undefined);
    expect(top < "a0").toBe(true);
    expect("a0" < between && between < "a1").toBe(true);
    expect("a1" < bottom).toBe(true);
  });
});

/** A manual clock and timer queue for backoff tests. */
function manualTime(): {
  now: () => number;
  setTimer: (fn: () => void, ms: number) => unknown;
  clearTimer: (handle: unknown) => void;
  advance: (ms: number) => void;
  pending: () => number;
} {
  let time = 1_000;
  let id = 0;
  let timers: Array<{ id: number; at: number; fn: () => void }> = [];
  return {
    now: () => time,
    setTimer: (fn, ms) => {
      id += 1;
      timers.push({ id, at: time + ms, fn });
      return id;
    },
    clearTimer: (handle) => {
      timers = timers.filter((timer) => timer.id !== handle);
    },
    advance: (ms) => {
      time += ms;
      const due = timers.filter((timer) => timer.at <= time);
      timers = timers.filter((timer) => timer.at > time);
      for (const timer of due) timer.fn();
    },
    pending: () => timers.length,
  };
}

async function flush(): Promise<void> {
  for (let i = 0; i < 5; i += 1) await Promise.resolve();
}

const unavailable = { code: "unavailable", message: "busy", retryable: true };
const listCalls = (fake: ReturnType<typeof deferredRpc>): PendingCall[] => fake.calls.filter((call) => call.method === "list_items");

describe("BoardController failure paths", () => {
  it("keeps a re-ranked column's old contents while its re-pull fails, then retries with backoff", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "demo", { perStatus: 2, now: time.now, setTimer: time.setTimer });
    const loading = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));
    await loading;

    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    fake.reject("list_items", unavailable);
    await flush();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(controller.store.isStale(todo)).toBe(true);
    expect(controller.store.total(todo)).toBe(2);
    expect(listCalls(fake)).toHaveLength(0);

    // A card created meanwhile has a fresh rank: it waits for the re-pull.
    controller.applyEvent(event(boardA, 3, "item_created", { item: card("tsk_3", todo, "Z9") }));
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(controller.store.total(todo)).toBe(3);

    time.advance(999);
    expect(listCalls(fake)).toHaveLength(0);
    time.advance(1);
    expect(listCalls(fake)).toHaveLength(1);
    fake.reject("list_items", unavailable);
    await flush();
    time.advance(1_999);
    expect(listCalls(fake)).toHaveLength(0);
    time.advance(1);
    expect(listCalls(fake)).toHaveLength(1);
    fake.resolve("list_items", page(boardA, 3, [card("tsk_3", todo, "Z9"), card("tsk_2", todo, "a0"), card("tsk_1", todo, "b0")]));
    await flush();
    expect(controller.store.isStale(todo)).toBe(false);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_3", "tsk_2", "tsk_1"]);
  });

  it("backs off failed page loads, stops in an error state, and resumes on a manual retry", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "demo", { perStatus: 1, now: time.now, setTimer: time.setTimer });
    const loading = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 3, next: "p2" },
    ]));
    await loading;

    let touched = 0;
    controller.store.subscribe(() => { touched += 1; });
    const fail = async (): Promise<void> => {
      const request = controller.loadMore(todo);
      fake.reject("list_items", unavailable);
      await request;
    };
    // Failures 1..PAGE_RETRIES back off 500, 1000, 2000, 4000 ms.
    for (const delay of [500, 1_000, 2_000, 4_000]) {
      await fail();
      expect(controller.store.pageError(todo)).toBe(false);
      // A column that re-renders right away does not re-request.
      await controller.loadMore(todo);
      time.advance(delay - 1);
      await controller.loadMore(todo);
      expect(listCalls(fake)).toHaveLength(0);
      const before = touched;
      time.advance(1);
      // The column is re-notified when the retry is due, and may request again.
      expect(touched).toBe(before + 1);
    }
    await fail();
    expect(controller.store.pageError(todo)).toBe(true);
    time.advance(120_000);
    await controller.loadMore(todo);
    expect(listCalls(fake)).toHaveLength(0);
    expect(time.pending()).toBe(0);

    const manual = controller.loadMore(todo, true);
    expect(controller.store.pageError(todo)).toBe(false);
    fake.resolve("list_items", page(boardA, 1, [card("tsk_2", todo, "a1")]));
    await manual;
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(controller.store.hasMore(todo)).toBe(false);
  });

  it("reloads a re-ranked column page by page and never orders stale ranks with fresh ones", async () => {
    const fake = deferredRpc();
    const old = ["a0", "a1", "a2", "a3"].map((rank, index) => card(`tsk_${index + 1}`, todo, rank, 2));
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: old, total: 4 },
    ]), { perStatus: 2, pageSize: 2 });

    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    expect(listCalls(fake)[0]?.params).toMatchObject({ limit: 2, status: todo });
    expect(listCalls(fake)[0]?.params).not.toHaveProperty("after");
    // Fresh order reverses the column; versions are unchanged by a re-rank.
    fake.resolve("list_items", page(boardA, 2, [card("tsk_4", todo, "c0", 2), card("tsk_3", todo, "c1", 2)], "p2"));
    await flush();
    // The old order is discarded: only freshly ranked cards are placed.
    expect(controller.store.columnIds(todo)).toEqual(["tsk_4", "tsk_3"]);
    expect(controller.store.hasMore(todo)).toBe(true);

    // A stale-ranked card updated by a newer event gets a fresh rank and is placed by it.
    controller.applyEvent(event(boardA, 3, "item_updated", { item: card("tsk_2", todo, "c2", 3), fields: ["title"] }));
    expect(controller.store.columnIds(todo)).toEqual(["tsk_4", "tsk_3"]);

    const next = controller.loadMore(todo);
    expect(listCalls(fake)[0]?.params).toMatchObject({ after: "p2", limit: 2 });
    fake.resolve("list_items", page(boardA, 3, [card("tsk_2", todo, "c2", 3), card("tsk_1", todo, "c3", 2)]));
    await next;
    expect(controller.store.columnIds(todo)).toEqual(["tsk_4", "tsk_3", "tsk_2", "tsk_1"]);
    expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("c3");
  });

  it("refuses an optimistic move into or out of a stale column", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), items: [card("tsk_2", doing, "a0")], total: 1 },
    ]));
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    expect(await controller.move("tsk_2" as ItemId, todo, "top")).toMatchObject({ ok: false, conflict: false });
    expect(await controller.move("tsk_1" as ItemId, doing, "top")).toMatchObject({ ok: false, conflict: false });
    expect(fake.calls.filter((call) => call.method === "move_item")).toHaveLength(0);
    expect(controller.store.columnIds(doing)).toEqual(["tsk_2"]);
  });

  it("addresses the board by its id after the first load, across a rename", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 2, next: "p2" },
    ]));
    expect(controller.boardRef).toBe(boardId);

    const { instructions: _text, ...summary } = board;
    controller.applyEvent(event(boardA, 2, "board_updated", { board: { ...summary, slug: "renamed", version: 2 }, fields: ["slug"], instructions_version: 1 }));
    expect(controller.store.board()?.slug).toBe("renamed");
    // Events carry no instructions text: the held text stays.
    expect(controller.store.board()?.instructions).toBe(board.instructions);

    const more = controller.loadMore(todo);
    expect(listCalls(fake)[0]?.params).toMatchObject({ board: boardId, kind: "task" });
    fake.resolve("list_items", page(boardA, 2, []));
    await more;

    controller.applyEvent(event(boardA, 3, "column_reranked", { status_id: todo }));
    expect(listCalls(fake)[0]?.params).toMatchObject({ board: boardId, kind: "task" });
    fake.resolve("list_items", page(boardA, 3, []));
    await flush();

    const reset = controller.reset();
    expect(fake.calls.find((call) => call.method === "get_board_view")?.params).toMatchObject({ board: boardId, kind: "task" });
    fake.resolve("get_board_view", snapshot(boardA, 3, [{ status: status(todo, 0), total: 0 }]));
    await reset;
  });

  it("marks the board deleted on board_deleted or a not_found re-pull, and stops requesting", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 2, next: "p2" },
    ]));
    controller.applyEvent(event(boardA, 2, "board_deleted", { board_id: boardId }));
    expect(controller.store.boardDeleted).toBe(true);
    await controller.loadMore(todo);
    expect(listCalls(fake)).toHaveLength(0);

    const other = await loadedController(deferredRpc(), snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    expect(other.store.boardDeleted).toBe(false);
    const fake2 = deferredRpc();
    const second = new BoardController(fake2.rpc, "demo");
    const first = second.load();
    fake2.resolve("get_board_view", snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    await first;
    const again = second.reset();
    fake2.reject("get_board_view", { code: "not_found", message: "board not found", retryable: false });
    await again;
    expect(second.store.boardDeleted).toBe(true);
  });
});

describe("BoardController resets, retries and disposal", () => {
  it("drops a page that was in flight when a reset rebuilt its column", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 6, next: "after-2" },
    ]), { perStatus: 2, pageSize: 2 });

    const stalePage = controller.loadMore(todo);
    const reset = controller.reset();
    // While the snapshot loads, the column is about to be rebuilt: no new page starts.
    await controller.loadMore(todo);
    expect(listCalls(fake)).toHaveLength(1);

    fake.resolve("get_board_view", snapshot(boardA, 5, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 6, next: "after-2b" },
    ]));
    await reset;
    // The page requested against the old column lands after the rebuild.
    fake.resolve("list_items", page(boardA, 5, [card("tsk_5", todo, "a4"), card("tsk_6", todo, "a5")], "after-6"));
    await stalePage;
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(controller.store.isLoading(todo)).toBe(false);

    // Paging resumes from the rebuilt column's own token.
    const next = controller.loadMore(todo);
    expect(listCalls(fake)[0]?.params).toMatchObject({ after: "after-2b" });
    fake.resolve("list_items", page(boardA, 5, [card("tsk_3", todo, "a2"), card("tsk_4", todo, "a3")], "after-4"));
    await next;
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2", "tsk_3", "tsk_4"]);
  });

  it("retries a failed reset snapshot with backoff and reopens the stream from the fresh cursor", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "demo", time);
    const first = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    await first;
    const reloaded: string[] = [];
    controller.onReloaded((cursor) => reloaded.push(cursor));

    let settled = false;
    const reset = controller.reset().then(() => { settled = true; });
    fake.reject("get_board_view", unavailable);
    await flush();
    expect(controller.store.outOfSync).toBe(true);
    expect(settled).toBe(false);
    time.advance(999);
    expect(fake.calls.filter((call) => call.method === "get_board_view")).toHaveLength(0);
    time.advance(1);
    await flush();
    expect(fake.calls.filter((call) => call.method === "get_board_view")).toHaveLength(1);
    fake.reject("get_board_view", unavailable);
    await flush();
    time.advance(1_999);
    expect(fake.calls.filter((call) => call.method === "get_board_view")).toHaveLength(0);
    time.advance(1);
    await flush();
    fake.resolve("get_board_view", snapshot(boardA, 9, [{ status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 }]));
    await reset;
    expect(settled).toBe(true);
    expect(controller.store.outOfSync).toBe(false);
    expect(reloaded).toEqual([cursor(boardA, 9)]);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
  });

  it("rejects a permanent snapshot failure instead of retrying it", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "missing", time);
    const load = controller.load();
    fake.reject("get_board_view", { code: "not_found", message: "no such board", retryable: false });
    await expect(load).rejects.toMatchObject({ code: "not_found" });
    expect(time.pending()).toBe(0);
    expect(controller.store.outOfSync).toBe(false);
  });

  it.each(["unsupported", "invalid_request"])("marks a held snapshot stale when a reset returns %s", async (code) => {
    const fake = deferredRpc();
    const time = manualTime();
    const empty = [{ status: status(todo, 0), total: 0 }];
    const controller = await loadedController(fake, snapshot(boardA, 1, empty), time);
    const { store } = controller;
    expect(store.outOfSync).toBe(false);

    const reset = controller.reset();
    fake.reject("get_board_view", { code, message: "snapshot rejected", retryable: false });
    await expect(reset).rejects.toMatchObject({ code });
    expect(time.pending()).toBe(0);
    expect(store.reloading).toBe(false);
    expect(store.cursor).toBe(cursor(boardA, 1));
    expect(store.outOfSync).toBe(true);

    const recovery = controller.reset();
    expect(store.reloading).toBe(true);
    expect(store.outOfSync).toBe(true);
    fake.resolve("get_board_view", snapshot(boardA, 2, empty));
    await recovery;
    expect(store.reloading).toBe(false);
    expect(store.cursor).toBe(cursor(boardA, 2));
    expect(store.outOfSync).toBe(false);
  });

  it("dispose cancels re-pull retries, aborts in-flight requests and closes tracked resources", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "demo", time);
    const load = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), items: [card("tsk_2", doing, "a0")], total: 2, next: "p2" },
    ]));
    await load;
    let closed = 0;
    controller.track({ close: () => { closed += 1; } });

    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    fake.reject("list_items", unavailable);
    await flush();
    expect(time.pending()).toBe(1);
    const inFlight = controller.loadMore(doing);
    const signal = listCalls(fake)[0]?.signal;
    expect(signal?.aborted).toBe(false);

    controller.dispose();
    expect(controller.isDisposed).toBe(true);
    expect(signal?.aborted).toBe(true);
    expect(closed).toBe(1);
    expect(time.pending()).toBe(0);
    time.advance(60_000);
    expect(listCalls(fake)).toHaveLength(1);

    // A late answer to the aborted request changes nothing.
    fake.resolve("list_items", page(boardA, 2, [card("tsk_3", doing, "a1")]));
    await inFlight;
    expect(controller.store.columnIds(doing)).toEqual(["tsk_2"]);
    await controller.loadMore(doing);
    controller.applyEvent(event(boardA, 3, "item_created", { item: card("tsk_4", doing, "a2") }));
    expect(controller.store.total(doing)).toBe(2);
    expect(fake.calls).toHaveLength(0);
  });

  it("disposes itself when the board is deleted, stopping a pending re-pull retry", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "demo", time);
    const load = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [{ status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 }]));
    await load;
    let closed = 0;
    controller.track({ close: () => { closed += 1; } });
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    fake.reject("list_items", unavailable);
    await flush();
    expect(time.pending()).toBe(1);

    controller.applyEvent(event(boardA, 3, "board_deleted", { board_id: boardId }));
    expect(controller.store.boardDeleted).toBe(true);
    expect(controller.isDisposed).toBe(true);
    expect(closed).toBe(1);
    expect(time.pending()).toBe(0);
    time.advance(60_000);
    expect(fake.calls).toHaveLength(0);
  });

  it("stops re-pulling a re-ranked column on a permanent error", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "demo", time);
    const load = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [{ status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 }]));
    await load;
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    fake.reject("list_items", { code: "not_found", message: "gone", retryable: false });
    await flush();
    expect(time.pending()).toBe(0);
    expect(controller.store.pageError(todo)).toBe(true);
  });
});

describe("BoardController move outcomes across re-ranks and reloads", () => {
  it("refreshes both columns when a move fails after its source column was re-ranked", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1"), card("tsk_3", todo, "a2")], total: 3 },
      { status: status(doing, 1), total: 0 },
    ]));

    const move = controller.move("tsk_1" as ItemId, doing, "top");
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1"]);

    // The source column is re-ranked and refreshed while the move is in flight:
    // tsk_1 is now last in the daemon's order.
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    fake.resolve("list_items", page(boardA, 2, [card("tsk_2", todo, "b0"), card("tsk_3", todo, "b1")]));
    await flush();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_3"]);

    fake.reject("move_item", unavailable);
    expect(await move).toMatchObject({ ok: false, conflict: false });
    // Back at its pre-move index, never hidden; both columns refresh.
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2", "tsk_3"]);
    expect(controller.store.columnIds(doing)).toEqual([]);
    expect(controller.store.isStale(todo)).toBe(true);
    expect(controller.store.isStale(doing)).toBe(true);
    expect(controller.store.total(todo)).toBe(3);
    expect(controller.store.total(doing)).toBe(0);
    // No per-card re-pull: the columns' first pages decide.
    expect(fake.calls.filter((call) => call.method === "get_item")).toHaveLength(0);
    expect(listCalls(fake).map((call) => (call.params as { status: string }).status).sort()).toEqual([doing, todo].sort());

    fake.resolve("list_items", page(boardA, 2, [card("tsk_2", todo, "b0"), card("tsk_3", todo, "b1"), card("tsk_1", todo, "b2")]), 0);
    fake.resolve("list_items", page(boardA, 2, []), 0);
    await flush();
    expect(controller.store.isStale(todo)).toBe(false);
    expect(controller.store.isStale(doing)).toBe(false);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_3", "tsk_1"]);
  });

  it("keeps the card visible in its source when only the target column was re-ranked", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), items: [card("tsk_9", doing, "a0")], total: 1 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: doing }));
    fake.reject("move_item", unavailable);
    expect(await move).toMatchObject({ ok: false });

    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(controller.store.isStale(todo)).toBe(true);
    expect(controller.store.isStale(doing)).toBe(true);
    // The target's re-rank pull, then the two refreshes from the rollback.
    const statuses = listCalls(fake).map((call) => (call.params as { status: string }).status);
    expect(statuses.filter((value) => value === todo)).toHaveLength(1);

    // The target's refresh lands first: the card is still shown in its source.
    const latestDoing = listCalls(fake).map((call) => (call.params as { status: string }).status).lastIndexOf(doing);
    fake.resolve("list_items", page(boardA, 2, [card("tsk_9", doing, "c0")]), latestDoing);
    await flush();
    expect(controller.store.columnIds(doing)).toEqual(["tsk_9"]);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);

    const todoIndex = listCalls(fake).map((call) => (call.params as { status: string }).status).indexOf(todo);
    fake.resolve("list_items", page(boardA, 2, [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")]), todoIndex);
    await flush();
    expect(controller.store.isStale(todo)).toBe(false);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    // The superseded first re-rank pull of the target is dropped by generation.
    fake.resolve("list_items", page(boardA, 2, [card("tsk_9", doing, "zz")]), 0);
    await flush();
    expect(controller.store.card("tsk_9" as ItemId)?.rank).toBe("c0");
    expect(fake.calls.filter((call) => call.method === "get_item")).toHaveLength(0);
  });

  it("retries a failed column refresh after a failed move", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = new BoardController(fake.rpc, "demo", time);
    const load = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    await load;
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: doing }));
    fake.reject("move_item", unavailable);
    await move;
    // Fail every pending refresh once.
    while (listCalls(fake).length > 0) fake.reject("list_items", unavailable);
    await flush();
    expect(controller.store.isStale(todo)).toBe(true);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    time.advance(1_000);
    await flush();
    expect(listCalls(fake).some((call) => (call.params as { status: string }).status === todo)).toBe(true);
    while (listCalls(fake).length > 0) {
      const call = listCalls(fake)[0];
      const statusId = (call?.params as { status: StatusId }).status;
      fake.resolve("list_items", page(boardA, 2, statusId === todo ? [card("tsk_1", todo, "a0")] : []));
    }
    await flush();
    expect(controller.store.isStale(todo)).toBe(false);
    expect(controller.store.isStale(doing)).toBe(false);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
  });

  it("does not let a get_item read before a re-rank override the refreshed column", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    fake.reject("move_item", { code: "conflict", message: "version", details: { reason: "version_mismatch", current_version: 2 }, retryable: false });
    await flush();
    // The conflict re-pull reads version 2 at its pre-re-rank rank…
    expect(fake.calls.find((call) => call.method === "get_item")).toBeDefined();
    // …while the stream installs version 2, re-ranks the column and its refresh lands.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_1", todo, "a5", 2), fields: ["title"] }));
    controller.applyEvent(event(boardA, 3, "column_reranked", { status_id: todo }));
    fake.resolve("list_items", page(boardA, 3, [card("tsk_2", todo, "c0"), card("tsk_1", todo, "c1", 2)]));
    await flush();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_1"]);

    fake.resolve("get_item", { item: card("tsk_1", todo, "a5", 2), cursor: cursor(boardA, 2) });
    expect(await move).toMatchObject({ ok: false, conflict: true });
    expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("c1");
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_1"]);
  });

  it("restores the original position when nothing changed under a failed move", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));
    const move = controller.move("tsk_2" as ItemId, doing, "top");
    fake.reject("move_item", unavailable);
    expect(await move).toMatchObject({ ok: false, conflict: false });
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(fake.calls.filter((call) => call.method === "get_item")).toHaveLength(0);
  });

  it("reports a move that succeeds during a reload as a success and leaves it to the snapshot", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    const reset = controller.reset();
    fake.resolve("move_item", { item: card("tsk_1", doing, "a0", 2), created: false, cursor: cursor(boardA, 2), replayed: false });
    expect(await move).toEqual({ ok: true });

    fake.resolve("get_board_view", snapshot(boardA, 2, [
      { status: status(todo, 0), total: 0 },
      { status: status(doing, 1), items: [card("tsk_1", doing, "a0", 2)], total: 1 },
    ]));
    await reset;
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1"]);
    expect(controller.store.total(doing)).toBe(1);
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
  });

  it("ignores a move result that lands after a board reset for placement; the stream's event places it", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    const reset = controller.reset();
    // The snapshot was read before the move committed.
    fake.resolve("get_board_view", snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    await reset;
    fake.resolve("move_item", { item: card("tsk_1", doing, "a0", 2), created: false, cursor: cursor(boardA, 2), replayed: false });
    expect(await move).toEqual({ ok: true });
    // The response crossed a new board epoch: it places nothing.
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    expect(controller.store.columnIds(doing)).toEqual([]);
    expect(controller.store.card("tsk_1" as ItemId)?.version).toBe(1);
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
    // The move's own event, after the snapshot's cursor, places it and moves the totals.
    controller.applyEvent(event(boardA, 2, "item_moved", { item: card("tsk_1", doing, "a0", 2), from_status: todo, reason: "move" }));
    expect(controller.store.columnIds(todo)).toEqual([]);
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1"]);
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(1);
  });
});

describe("BoardController column-set changes", () => {
  it("reloads when a pending move's destination is deleted, and the late move result changes nothing", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), items: [card("tsk_5", doing, "a0")], total: 1 },
    ]));
    const reloads: string[] = [];
    controller.onReloaded((value) => reloads.push(value));

    const move = controller.move("tsk_1" as ItemId, doing, "top");
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1", "tsk_5"]);

    // Another client deletes `doing`, moving its persisted task to `todo`.
    controller.applyEvent(event(boardA, 2, "item_moved", { item: card("tsk_5", todo, "a2", 2), from_status: doing, reason: "status_deleted" }));
    controller.applyEvent(event(boardA, 3, "status_deleted", { status_id: doing, moved_to: todo, moved: 1 }));
    expect(fake.calls.filter((call) => call.method === "get_board_view")).toHaveLength(1);

    fake.resolve("get_board_view", {
      ...snapshot(boardA, 3, [
        { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1"), card("tsk_5", todo, "a2", 2)], total: 3 },
      ]),
    });
    await flush();
    expect(reloads).toEqual([cursor(boardA, 3)]);

    // The move into the deleted column fails after the reload.
    fake.reject("move_item", { code: "invalid_request", message: "status not found", retryable: false });
    expect(await move).toMatchObject({ ok: false, conflict: false });

    expect(controller.store.statuses().map((item) => item.id)).toEqual([todo]);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2", "tsk_5"]);
    expect(controller.store.card("tsk_1" as ItemId)?.status_id).toBe(todo);
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
    expect(controller.store.total(todo)).toBe(3);
    expect(fake.calls).toHaveLength(0);

    // Later events for the task still apply: it was never tombstoned.
    controller.applyEvent(event(boardA, 4, "item_updated", { item: card("tsk_1", todo, "a0", 2, { title: "renamed" }), fields: ["title"] }));
    expect(controller.store.card("tsk_1" as ItemId)?.title).toBe("renamed");
  });

  it("also discards a successful late move result when the reload already shows the server's state", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    controller.applyEvent(event(boardA, 2, "status_updated", { status: { ...status(doing, 1), name: "Doing now" } }));
    fake.resolve("get_board_view", snapshot(boardA, 3, [
      { status: status(todo, 0), total: 0 },
      { status: { ...status(doing, 1), name: "Doing now" }, items: [card("tsk_1", doing, "a0", 2)], total: 1 },
    ]));
    await flush();
    // The same version the snapshot holds: applied by the version rule, i.e. no change.
    fake.resolve("move_item", { item: card("tsk_1", doing, "a0", 2), created: false, cursor: cursor(boardA, 2), replayed: false });
    expect(await move).toEqual({ ok: true });
    expect(controller.store.status(doing)?.name).toBe("Doing now");
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1"]);
    expect(controller.store.total(doing)).toBe(1);
  });

  it("reloads the board for every column-set change", async () => {
    for (const [kind, data] of [
      ["status_created", { status: status("sts_new" as StatusId, 2) }],
      ["status_updated", { status: { ...status(todo, 0), name: "Renamed" } }],
      ["statuses_reordered", { statuses: [status(doing, 0), status(todo, 1)] }],
      ["status_deleted", { status_id: doing, moved: 0 }],
    ] as const) {
      const fake = deferredRpc();
      const controller = await loadedController(fake, snapshot(boardA, 1, [
        { status: status(todo, 0), total: 0 },
        { status: status(doing, 1), total: 0 },
      ]));
      controller.applyEvent(event(boardA, 2, kind, data));
      expect(fake.calls.map((call) => call.method), kind).toEqual(["get_board_view"]);
    }
  });
});

describe("BoardController move settlement", () => {
  it("settles a no-op move at once even when its response cursor is ahead because another board wrote", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 3), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));
    // Dropped where it already is: the daemon answers with the same version
    // and the cursor of its latest event, which belongs to another board.
    const noop = controller.move("tsk_1" as ItemId, todo, { before: "tsk_2" });
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(true);
    fake.resolve("move_item", { item: card("tsk_1", todo, "a0", 3), created: false, cursor: cursor(boardA, 50), replayed: false });
    expect(await noop).toEqual({ ok: true });
    expect(controller.store.lastSeq).toBe(1);
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
    expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("a0");
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(controller.store.total(todo)).toBe(2);

    // Draggable again right away: a second move is sent.
    const next = controller.move("tsk_1" as ItemId, doing, "top");
    expect(fake.calls.filter((call) => call.method === "move_item")).toHaveLength(1);
    expect(controller.store.total(doing)).toBe(1);
    fake.resolve("move_item", { item: card("tsk_1", doing, "a0", 4), created: false, cursor: cursor(boardA, 51), replayed: false });
    expect(await next).toEqual({ ok: true });
    controller.applyEvent(event(boardA, 51, "item_moved", { item: card("tsk_1", doing, "a0", 4), from_status: todo, reason: "move" }));
    expect(controller.store.total(todo)).toBe(1);
    expect(controller.store.total(doing)).toBe(1);
  });

  it("a late response of an earlier move does not clear a later move's provisional marker", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));
    // Move 1 commits and its event arrives before its response.
    const first = controller.move("tsk_1" as ItemId, doing, "top");
    controller.applyEvent(event(boardA, 2, "item_moved", { item: card("tsk_1", doing, "a0", 2), from_status: todo, reason: "move" }));
    // The user drags the same card again (move 2) while move 1's response is late.
    const second = controller.move("tsk_1" as ItemId, todo, "bottom");
    const sent = fake.calls.filter((call) => call.method === "move_item").length;
    expect(sent).toBe(2);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_1"]);
    // Move 1's late response must not clear move 2's marker...
    fake.resolve("move_item", { item: card("tsk_1", doing, "a0", 2), created: false, cursor: cursor(boardA, 2), replayed: false });
    expect(await first).toEqual({ ok: true });
    // ...so move 2's failure still rolls the card back to where the server has it.
    fake.reject("move_item", unavailable);
    expect(await second).toMatchObject({ ok: false, conflict: false });
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1"]);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2"]);
    expect(controller.store.total(todo)).toBe(1);
    expect(controller.store.total(doing)).toBe(1);
  });

  it("settles a cross-column no-op whose card the server already holds, without waiting", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    expect(controller.store.total(doing)).toBe(1);
    fake.resolve("move_item", { item: card("tsk_1", todo, "a0"), created: false, cursor: cursor(boardA, 9), replayed: false });
    expect(await move).toEqual({ ok: true });
    // Nothing changed on the server: the server card is the truth, totals unchanged.
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    expect(controller.store.columnIds(doing)).toEqual([]);
    expect(controller.store.total(todo)).toBe(1);
    expect(controller.store.total(doing)).toBe(0);
  });

  for (const order of ["response first", "event first"] as const) {
    it(`settles a real move exactly once with the ${order}`, async () => {
      const fake = deferredRpc();
      const controller = await loadedController(fake, snapshot(boardA, 1, [
        { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
        { status: status(doing, 1), total: 0 },
      ]));
      const seen: Array<[number, number]> = [];
      controller.store.subscribe(() => seen.push([controller.store.total(todo), controller.store.total(doing)]));
      const move = controller.move("tsk_1" as ItemId, doing, "top");
      const moved = card("tsk_1", doing, "b0", 2);
      const respond = (): void =>
        fake.resolve("move_item", { item: moved, created: false, cursor: cursor(boardA, 2), replayed: false });
      const stream = (): void =>
        controller.applyEvent(event(boardA, 2, "item_moved", { item: moved, from_status: todo, reason: "move" }));
      if (order === "response first") {
        respond();
        expect(await move).toEqual({ ok: true });
        expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
        stream();
      } else {
        stream();
        expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
        respond();
        expect(await move).toEqual({ ok: true });
      }
      expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
      expect(controller.store.columnIds(doing)).toEqual(["tsk_1"]);
      expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("b0");
      expect(controller.store.total(todo)).toBe(1);
      expect(controller.store.total(doing)).toBe(1);
      // The totals never double-counted on the way.
      expect(seen.every(([from, to]) => from === 1 && to === 1)).toBe(true);
    });
  }
});

describe("BoardController move responses only place cards in unchanged columns", () => {
  it("keeps the refreshed rank when a no-op response arrives after a re-rank and refresh", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1"), card("tsk_3", todo, "a2")], total: 3 },
    ]));
    // Dropped where it already is (a no-op on the server).
    const move = controller.move("tsk_1" as ItemId, todo, { before: "tsk_2" });
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    fake.resolve("list_items", page(boardA, 2, [card("tsk_1", todo, "c0"), card("tsk_2", todo, "c1"), card("tsk_3", todo, "c2")]));
    await flush();
    expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("c0");

    // The late no-op answer carries the pre-re-rank rank.
    fake.resolve("move_item", { item: card("tsk_1", todo, "a0"), created: false, cursor: cursor(boardA, 1), replayed: false });
    expect(await move).toEqual({ ok: true });
    expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("c0");
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2", "tsk_3"]);
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
    expect(controller.store.isStale(todo)).toBe(false);
    expect(fake.calls).toHaveLength(0);
    // A later card is still ordered against fresh ranks only.
    controller.applyEvent(event(boardA, 3, "item_created", { item: card("tsk_4", todo, "c05") }));
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_4", "tsk_2", "tsk_3"]);
  });

  it("never re-places a card by a newer response's old rank after the target was re-ranked and refreshed", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), items: [card("tsk_5", doing, "a0"), card("tsk_6", doing, "a1")], total: 2 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, "top");
    // The move commits (v2 at rank "0z"), then `doing` is re-ranked and refreshed.
    controller.applyEvent(event(boardA, 2, "item_moved", { item: card("tsk_1", doing, "0z", 2), from_status: todo, reason: "move" }));
    controller.applyEvent(event(boardA, 3, "column_reranked", { status_id: doing }));
    fake.resolve("list_items", page(boardA, 3, [card("tsk_5", doing, "c0"), card("tsk_1", doing, "c1", 2), card("tsk_6", doing, "c2")]));
    await flush();
    expect(controller.store.columnIds(doing)).toEqual(["tsk_5", "tsk_1", "tsk_6"]);

    fake.resolve("move_item", { item: card("tsk_1", doing, "0z", 2), created: false, cursor: cursor(boardA, 2), replayed: false });
    expect(await move).toEqual({ ok: true });
    // Same version: applied only by version, so the refreshed rank stays.
    expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("c1");
    expect(controller.store.columnIds(doing)).toEqual(["tsk_5", "tsk_1", "tsk_6"]);
    expect(controller.store.total(todo)).toBe(0);
    expect(controller.store.total(doing)).toBe(3);
    expect(fake.calls).toHaveLength(0);
  });

  it("applies a strictly newer response by version only, parking the card while both columns refresh", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
      { status: status(doing, 1), items: [card("tsk_5", doing, "a0"), card("tsk_6", doing, "a1")], total: 2 },
    ]));
    const move = controller.move("tsk_1" as ItemId, doing, { after: "tsk_5" });
    expect(controller.store.columnIds(doing)).toEqual(["tsk_5", "tsk_1", "tsk_6"]);
    // `doing` is re-ranked before the move commits; its refresh lands without tsk_1.
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: doing }));
    fake.resolve("list_items", page(boardA, 2, [card("tsk_5", doing, "c0"), card("tsk_6", doing, "c2")]));
    await flush();

    // The response (v2, rank "c1") crosses the refresh: content by version, never placement.
    fake.resolve("move_item", { item: card("tsk_1", doing, "c1", 2), created: false, cursor: cursor(boardA, 3), replayed: false });
    expect(await move).toEqual({ ok: true });
    expect(controller.store.card("tsk_1" as ItemId)?.version).toBe(2);
    expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
    expect(controller.store.isStale(doing)).toBe(true);
    expect(controller.store.isStale(todo)).toBe(true);
    // Still visible, in its column, while the fresh pages decide.
    expect(controller.store.columnIds(doing)).toContain("tsk_1");

    for (const call of [...listCalls(fake)]) {
      const statusId = (call.params as { status: StatusId }).status;
      fake.resolve("list_items", page(boardA, 3, statusId === doing
        ? [card("tsk_5", doing, "c0"), card("tsk_1", doing, "c1", 2), card("tsk_6", doing, "c2")]
        : [card("tsk_2", todo, "a1")]));
    }
    await flush();
    expect(controller.store.columnIds(doing)).toEqual(["tsk_5", "tsk_1", "tsk_6"]);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2"]);
    controller.applyEvent(event(boardA, 3, "item_moved", { item: card("tsk_1", doing, "c1", 2), from_status: todo, reason: "move" }));
    expect(controller.store.total(todo)).toBe(1);
    expect(controller.store.total(doing)).toBe(3);
  });

  it("does not roll a card back to its old rank once a refreshed page has placed it", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0"), card("tsk_2", todo, "a1")], total: 2 },
    ]));
    const move = controller.move("tsk_1" as ItemId, todo, { after: "tsk_2" });
    controller.applyEvent(event(boardA, 2, "column_reranked", { status_id: todo }));
    fake.resolve("list_items", page(boardA, 2, [card("tsk_1", todo, "c0"), card("tsk_2", todo, "c1")]));
    await flush();
    fake.reject("move_item", unavailable);
    expect(await move).toMatchObject({ ok: false });
    expect(controller.store.card("tsk_1" as ItemId)?.rank).toBe("c0");
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    expect(controller.store.isStale(todo)).toBe(false);
    expect(fake.calls).toHaveLength(0);
  });
});

describe("BoardController items of both kinds", () => {
  const planned = "sts_planned" as StatusId;
  const active = "sts_active" as StatusId;

  it("asks for its own kind and leaves the other kind's items, totals and statuses alone", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]));
    expect(controller.kind).toBe("task");

    // A project created, moved and deleted on the same board: not this view's.
    controller.applyEvent(event(boardA, 2, "item_created", { item: card("prj_9", todo, "a1") }));
    controller.applyEvent(event(boardA, 3, "item_moved", { item: card("prj_9", doing, "a0", 2), from_status: todo, reason: "move" }));
    controller.applyEvent(event(boardA, 4, "item_deleted", { item_id: "prj_9", kind: "project", status_id: doing, version: 3 }));
    controller.applyEvent(event(boardA, 5, "item_counters", { item_id: "prj_9", comment_count: 0, task_count: 4, open_task_count: 1 }));
    controller.applyEvent(event(boardA, 6, "status_created", { status: status("sts_new" as StatusId, 9, "project") }));
    controller.applyEvent(event(boardA, 7, "statuses_reordered", { kind: "project", statuses: [] }));
    expect(controller.store.card("prj_9" as ItemId)).toBeUndefined();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    expect(controller.store.total(todo)).toBe(1);
    expect(controller.store.total(doing)).toBe(0);
    expect(fake.calls.filter((call) => call.method === "get_board_view")).toHaveLength(0);
    expect(controller.store.lastSeq).toBe(7);

    // Its own kind's column-set change still reloads.
    controller.applyEvent(event(boardA, 8, "status_deleted", { status_id: doing, kind: "task", moved: 0 }));
    expect(fake.calls.filter((call) => call.method === "get_board_view")).toHaveLength(1);
  });

  it("shows projects in the project view and applies their task counters by seq", async () => {
    const fake = deferredRpc();
    const controller = new BoardController(fake.rpc, "demo", { kind: "project" });
    const loading = controller.load();
    expect(fake.calls[0]?.params).toMatchObject({ board: "demo", kind: "project" });
    fake.resolve("get_board_view", snapshot(boardA, 1, [
      { status: status(planned, 0, "project"), items: [card("prj_1", planned, "a0", 1, { task_count: 2, open_task_count: 2 })], total: 2, next: "p2" },
      { status: status(active, 1, "project"), total: 0 },
    ]));
    await loading;

    // A task moving to done changes its project's counters; the task itself is not shown.
    controller.applyEvent(event(boardA, 2, "item_moved", { item: card("tsk_5", active, "a0", 2), from_status: planned, reason: "move" }));
    controller.applyEvent(event(boardA, 3, "item_counters", { item_id: "prj_1", comment_count: 0, task_count: 2, open_task_count: 1 }));
    expect(controller.store.total(planned)).toBe(2);
    expect(controller.store.total(active)).toBe(0);
    expect(controller.store.card("prj_1" as ItemId)).toMatchObject({ task_count: 2, open_task_count: 1 });
    expect(controller.store.card("tsk_5" as ItemId)).toBeUndefined();

    // Counters of a project on an unloaded page wait in the map; its late page cannot install older ones.
    controller.applyEvent(event(boardA, 4, "item_counters", { item_id: "prj_2", comment_count: 1, task_count: 5, open_task_count: 3 }));
    const more = controller.loadMore(planned);
    expect(listCalls(fake)[0]?.params).toMatchObject({ kind: "project", status: planned });
    fake.resolve("list_items", page(boardA, 3, [card("prj_2", planned, "a1", 1, { task_count: 4, open_task_count: 4 })]));
    await more;
    expect(controller.store.card("prj_2" as ItemId)).toMatchObject({ comment_count: 1, task_count: 5, open_task_count: 3 });

    // A move of a project uses move_item with its version.
    const moving = controller.move("prj_1" as ItemId, active, "top");
    expect(fake.calls.find((call) => call.method === "move_item")?.params).toMatchObject({ item: "prj_1", to: { status: active }, if_version: 1 });
    fake.resolve("move_item", { item: card("prj_1", active, "a0", 2, { task_count: 2, open_task_count: 1 }), created: false, cursor: cursor(boardA, 5), replayed: false });
    expect(await moving).toEqual({ ok: true });
    controller.applyEvent(event(boardA, 5, "item_moved", { item: card("prj_1", active, "a0", 2, { task_count: 2, open_task_count: 1 }), from_status: planned, reason: "move" }));
    expect(controller.store.total(active)).toBe(1);
    expect(controller.store.total(planned)).toBe(1);
  });

  it("applies owner and subscriber changes by version", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
    ]));
    const owner = { id: "agt_builder", name: "builder" };
    controller.applyEvent(event(boardA, 2, "owner_changed", { item: card("tsk_1", todo, "a0", 2, { owner }) }));
    controller.applyEvent(event(boardA, 3, "subscribers_changed", {
      item: card("tsk_1", todo, "a0", 3, { owner, subscriber_ids: ["agt_w"], subscriber_count: 1 }), added: [{ id: "agt_w", name: "w" }], removed: [],
    }));
    // A replayed older owner change is ignored.
    controller.applyEvent(event(boardA, 4, "owner_changed", { item: card("tsk_1", todo, "a0", 2) }));
    expect(controller.store.card("tsk_1" as ItemId)).toMatchObject({ owner, subscriber_count: 1, version: 3 });
  });

  it("takes a status_category-only item_updated at an equal version, never its placement or other fields", async () => {
    const fake = deferredRpc();
    const review = { ...status(doing, 1), category: "review" as const };
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 2, { status_category: "active" }), card("tsk_2", todo, "a1", 1, { status_category: "active" })], total: 2 },
      { status: review, total: 0 },
    ]));
    const one = "tsk_1" as ItemId;
    const two = "tsk_2" as ItemId;
    // The status was reclassified: no version bump.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_1", todo, "zz", 2, { status_category: "blocked", title: "stale" }), fields: ["status_category"] }));
    expect(controller.store.card(one)).toMatchObject({ version: 2, status_category: "blocked", rank: "a0", title: "tsk_1" });
    // Other equal-version updates and older category updates stay ignored.
    controller.applyEvent(event(boardA, 3, "item_updated", { item: card("tsk_1", todo, "a0", 2, { status_category: "done" }), fields: ["title"] }));
    controller.applyEvent(event(boardA, 4, "item_updated", { item: card("tsk_1", todo, "a0", 1, { status_category: "done" }), fields: ["status_category"] }));
    expect(controller.store.card(one)?.status_category).toBe("blocked");

    // An optimistic move carries its target column's category; a category
    // update for the card's old place neither moves it back nor changes it.
    void controller.move(two, doing, "bottom");
    expect(controller.store.card(two)).toMatchObject({ status_id: doing, status_category: "review" });
    controller.applyEvent(event(boardA, 5, "item_updated", { item: card("tsk_2", todo, "a1", 1, { status_category: "queued" }), fields: ["status_category"] }));
    expect(controller.store.card(two)).toMatchObject({ status_id: doing, status_category: "review" });
    expect(controller.store.columnIds(doing)).toEqual([two]);
    // A failed move restores the card's own place and category.
    fake.reject("move_item", { code: "conflict" });
    await Promise.resolve();
    expect(controller.store.card(two)).toMatchObject({ status_id: todo, status_category: "active" });
    expect(controller.store.columnIds(todo)).toEqual([one, two]);
  });

  it("reads a card it does not hold when an item_updated brings it without its status category, and stores nothing from that event", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { status_category: "active" })], total: 2 },
      { status: status(doing, 1), total: 0 },
    ]));
    const reads = (): number => fake.calls.filter((call) => call.method === "get_item").length;
    const two = "tsk_2" as ItemId;
    // A card the store does not hold, in an event without a status category: the event is incomplete, so it is read, not stored.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_2", todo, "a1", 2), fields: ["waiting_on"] }));
    expect(controller.store.card(two)).toBeUndefined();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    expect(fake.calls.filter((call) => call.method === "get_item").map((call) => call.params)).toEqual([{ item: two }]);
    fake.resolve("get_item", { item: card("tsk_2", todo, "a1", 2, { status_category: "active" }), cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.card(two)).toMatchObject({ version: 2, status_category: "active" });
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);

    // A failed read leaves nothing stored and asks again for nothing.
    controller.applyEvent(event(boardA, 3, "item_updated", { item: card("tsk_3", todo, "a2", 1), fields: ["waiting_on"] }));
    expect(reads()).toBe(1);
    fake.reject("get_item", { code: "internal" });
    await flush();
    expect(controller.store.card("tsk_3" as ItemId)).toBeUndefined();
    expect(reads()).toBe(0);

    // A card the store holds takes the same event as before, by version, with no read.
    controller.applyEvent(event(boardA, 4, "item_updated", { item: card("tsk_1", todo, "a0", 2, { title: "Renamed" }), fields: ["title"] }));
    expect(controller.store.card("tsk_1" as ItemId)).toMatchObject({ version: 2, title: "Renamed" });
    // A deleted card's incomplete event is dropped without a read.
    controller.applyEvent(event(boardA, 5, "item_deleted", { item_id: "tsk_4", status_id: todo, version: 1 }));
    controller.applyEvent(event(boardA, 6, "item_updated", { item: card("tsk_4", todo, "a3", 2), fields: ["waiting_on"] }));
    expect(controller.store.card("tsk_4" as ItemId)).toBeUndefined();
    expect(reads()).toBe(0);

  });

  it("keeps the newest version it has seen for a card it does not hold, and a read that finishes late does not replace a newer version", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { status_category: "active" })], total: 3, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    const five = "tsk_5" as ItemId;
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_5", todo, "a4", 3), fields: ["waiting_on"] }));
    fake.reject("get_item", { code: "internal" });
    await flush();
    // A later incomplete event at a lower version leaves the newest version at 3.
    controller.applyEvent(event(boardA, 3, "item_updated", { item: card("tsk_5", todo, "a4", 2), fields: ["waiting_on"] }));
    fake.reject("get_item", { code: "internal" });
    await flush();
    // Also when the read fails: a page read at a lower version does not store the card.
    let loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 3, [card("tsk_5", todo, "a4", 2, { status_category: "active" })], "more"));
    await loading;
    expect(controller.store.card(five)).toBeUndefined();
    loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 3, [card("tsk_5", todo, "a4", 3, { status_category: "active" })]));
    await loading;
    expect(controller.store.card(five)).toMatchObject({ version: 3 });

    // A read that finishes late does not replace a newer version.
    const six = "tsk_6" as ItemId;
    controller.applyEvent(event(boardA, 4, "item_updated", { item: card("tsk_6", todo, "a5", 3), fields: ["waiting_on"] }));
    controller.applyEvent(event(boardA, 5, "item_updated", { item: card("tsk_6", doing, "a2", 4, { status_category: "active", title: "Newer" }), fields: ["title"] }));
    const newer = { version: 4, title: "Newer", status_id: doing, rank: "a2" };
    expect(controller.store.card(six)).toMatchObject(newer);
    const columns = { todo: [...controller.store.columnIds(todo)], doing: [...controller.store.columnIds(doing)] };
    expect(columns.doing).toEqual([six]);
    // The late read names the card in another column and rank, at the older version.
    fake.resolve("get_item", { item: card("tsk_6", todo, "a5", 3, { status_category: "active" }), cursor: cursor(boardA, 5) });
    await flush();
    expect(controller.store.card(six)).toMatchObject(newer);
    expect(controller.store.columnIds(todo)).toEqual(columns.todo);
    expect(controller.store.columnIds(doing)).toEqual(columns.doing);
  });

  it("places a card in its column when it lies in the range the pages covered, whichever of the page and the read comes first, and leaves it out beyond that range", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { status_category: "active" })], total: 5, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    const ids = (): readonly string[] => controller.store.columnIds(todo);
    const full = (id: string, rank: string, version: number): ItemCard => card(id, todo, rank, version, { status_category: "active" });
    // A complete card ranked before the snapshot's last row is inside the range the snapshot covered: it is placed at once.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: full("tsk_0", "a", 1), fields: ["title"] }));
    expect(ids()).toEqual(["tsk_0", "tsk_1"]);
    // The page comes first: its last row is the card at an older version than the incomplete event names, so the page does not store it. The read then stores it inside the covered range.
    controller.applyEvent(event(boardA, 3, "item_updated", { item: card("tsk_5", todo, "a4", 3), fields: ["waiting_on"] }));
    let loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 3, [full("tsk_2", "a2", 1), full("tsk_5", "a4", 2)], "more"));
    await loading;
    expect(ids()).toEqual(["tsk_0", "tsk_1", "tsk_2"]);
    fake.resolve("get_item", { item: full("tsk_5", "a4", 3), cursor: cursor(boardA, 3) });
    await flush();
    expect(ids()).toEqual(["tsk_0", "tsk_1", "tsk_2", "tsk_5"]);

    // The read comes first: the card is beyond the covered range, so it waits; the page that covers it places it.
    controller.applyEvent(event(boardA, 4, "item_updated", { item: card("tsk_7", todo, "a6", 3), fields: ["waiting_on"] }));
    fake.resolve("get_item", { item: full("tsk_7", "a6", 3), cursor: cursor(boardA, 4) });
    await flush();
    expect(ids()).toEqual(["tsk_0", "tsk_1", "tsk_2", "tsk_5"]);
    loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 4, [full("tsk_7", "a6", 2)], "more"));
    await loading;
    expect(ids()).toEqual(["tsk_0", "tsk_1", "tsk_2", "tsk_5", "tsk_7"]);

    // A card beyond the range still waits; the last page places it.
    controller.applyEvent(event(boardA, 5, "item_updated", { item: card("tsk_8", todo, "a9", 1), fields: ["waiting_on"] }));
    fake.resolve("get_item", { item: full("tsk_8", "a9", 1), cursor: cursor(boardA, 5) });
    await flush();
    expect(ids()).toEqual(["tsk_0", "tsk_1", "tsk_2", "tsk_5", "tsk_7"]);
    loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 5, [full("tsk_9", "a9a", 1)]));
    await loading;
    expect(ids()).toEqual(["tsk_0", "tsk_1", "tsk_2", "tsk_5", "tsk_7", "tsk_8", "tsk_9"]);
  });

  it("applies the read of an incomplete event when another column is re-ranked meanwhile, and drops it when its own column is", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { status_category: "active" })], total: 3 },
      { status: status(doing, 1), total: 0 },
    ]));
    const full = (id: string, rank: string, version: number): ItemCard => card(id, todo, rank, version, { status_category: "active" });
    // Another column is re-ranked while the read is in flight: the answer is applied.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_2", todo, "a1", 2), fields: ["waiting_on"] }));
    controller.applyEvent(event(boardA, 3, "column_reranked", { status_id: doing }));
    fake.resolve("get_item", { item: full("tsk_2", "a1", 2), cursor: cursor(boardA, 3) });
    await flush();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    // Its own column is re-ranked while the read is in flight: the answer is dropped, and the fresh page decides.
    controller.applyEvent(event(boardA, 4, "item_updated", { item: card("tsk_3", todo, "a2", 2), fields: ["waiting_on"] }));
    controller.applyEvent(event(boardA, 5, "column_reranked", { status_id: todo }));
    fake.resolve("get_item", { item: full("tsk_3", "a2", 2), cursor: cursor(boardA, 5) });
    await flush();
    expect(controller.store.card("tsk_3" as ItemId)).toBeUndefined();
    // A read that starts while its column refreshes is applied: the card is held and not shown, and the fresh first page places it.
    const refreshOf = (status: StatusId): number => fake.calls.filter((call) => call.method === "list_items").findIndex((call) => (call.params as { status?: string }).status === status);
    controller.applyEvent(event(boardA, 6, "item_updated", { item: card("tsk_4", todo, "a3", 2), fields: ["waiting_on"] }));
    fake.resolve("get_item", { item: full("tsk_4", "a3", 2), cursor: cursor(boardA, 6) });
    await flush();
    expect(controller.store.card("tsk_4" as ItemId)).toMatchObject({ version: 2 });
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2"]);
    fake.resolve("list_items", page(boardA, 6, [full("tsk_1", "a0", 1), full("tsk_2", "a1", 2), full("tsk_5", "a4", 1)], "more"), refreshOf(todo));
    await flush();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2", "tsk_4", "tsk_5"]);
  });

  it("drops the read of an incomplete event that names a column the board has not observed, and keeps the newest version it has seen", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { status_category: "active" })], total: 3, next: "more" },
      { status: status(doing, 1), total: 0 },
    ]));
    const nine = "tsk_9" as ItemId;
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_9", todo, "a2", 3), fields: ["waiting_on"] }));
    // The answer names a status that is in no column of the board yet: it is dropped.
    fake.resolve("get_item", { item: card("tsk_9", "sts_new" as StatusId, "a2", 3, { status_category: "active" }), cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.card(nine)).toBeUndefined();
    // The newest version it has seen is kept: a page card at a lower version is not stored.
    const loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 2, [card("tsk_9", todo, "a2", 2, { status_category: "active" })], "more"));
    await loading;
    expect(controller.store.card(nine)).toBeUndefined();
  });

  it("counts every row of a page in the range of its column, and places a card by the range of the column that receives it", async () => {
    const fake = deferredRpc();
    const review = "sts_review" as StatusId;
    const full = (id: string, statusId: StatusId, rank: string, version: number): ItemCard => card(id, statusId, rank, version, { status_category: "active" });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [full("tsk_1", todo, "a0", 1)], total: 6, next: "more" },
      { status: status(doing, 1), items: [full("tsk_6", doing, "a5", 1)], total: 3, next: "more" },
      { status: status(review, 2), total: 1, next: "more" },
    ]));
    // A page whose last row has another status raises the range of the column that was asked for: a card ranked below that row is placed.
    let loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 2, [full("tsk_2", todo, "a2", 1), full("tsk_9", doing, "a7", 1)], "more"));
    await loading;
    controller.applyEvent(event(boardA, 3, "item_updated", { item: card("tsk_4", todo, "a4", 2), fields: ["waiting_on"] }));
    fake.resolve("get_item", { item: full("tsk_4", todo, "a4", 2), cursor: cursor(boardA, 3) });
    await flush();
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1", "tsk_2", "tsk_4"]);
    // A card moves into a column: it is placed by the range of that column, inside it at once and above it not.
    controller.applyEvent(event(boardA, 4, "item_moved", { item: full("tsk_1", doing, "a2", 2), from_status: todo, reason: "move" }));
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1", "tsk_6"]);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_4"]);
    controller.applyEvent(event(boardA, 5, "item_moved", { item: full("tsk_2", doing, "a9", 2), from_status: todo, reason: "move" }));
    expect(controller.store.columnIds(doing)).toEqual(["tsk_1", "tsk_6"]);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_4"]);
    // A column with a further page and no row read: nothing is placed until a page covers the card.
    controller.applyEvent(event(boardA, 6, "item_updated", { item: full("tsk_8", review, "a1", 1), fields: ["title"] }));
    expect(controller.store.card("tsk_8" as ItemId)).toMatchObject({ version: 1 });
    expect(controller.store.columnIds(review)).toEqual([]);
    loading = controller.loadMore(review);
    fake.resolve("list_items", page(boardA, 6, [full("tsk_10", review, "a3", 1)], "more"));
    await loading;
    expect(controller.store.columnIds(review)).toEqual(["tsk_8", "tsk_10"]);
  });

  it("places an optimistic move by the range of the column that receives it", async () => {
    const fake = deferredRpc();
    const full = (id: string, statusId: StatusId, rank: string, version: number): ItemCard => card(id, statusId, rank, version, { status_category: "active" });
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [full("tsk_1", todo, "a0", 1), full("tsk_2", todo, "a1", 1)], total: 5, next: "more" },
      { status: status(doing, 1), items: [full("tsk_6", doing, "a5", 1), full("tsk_7", doing, "a6", 1)], total: 4, next: "more" },
    ]));
    const one = "tsk_1" as ItemId;
    // A drop after the last visible card lies above the range of a column with a further page: the card is held, and no page changes that.
    const dropped = controller.move(one, todo, "bottom");
    expect(controller.store.card(one)).toMatchObject({ status_id: todo });
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2"]);
    let loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 2, [full("tsk_3", todo, "a1V", 1)], "more"));
    await loading;
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_3"]);
    expect(controller.store.card(one)).toBeDefined();
    // The answer of the move gives the real rank, still above the range: the card stays held until a page covers it.
    fake.resolve("move_item", { item: full("tsk_1", todo, "a1c", 2), cursor: cursor(boardA, 3) });
    expect(await dropped).toEqual({ ok: true });
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_3"]);
    loading = controller.loadMore(todo);
    fake.resolve("list_items", page(boardA, 3, [full("tsk_5", todo, "a2", 1)], "more"));
    await loading;
    expect(controller.store.columnIds(todo)).toEqual(["tsk_2", "tsk_3", "tsk_1", "tsk_5"]);

    // A failed move of a card dropped above the range gives the card back to its place.
    const failed = controller.move("tsk_6" as ItemId, doing, "bottom");
    expect(controller.store.columnIds(doing)).toEqual(["tsk_7"]);
    fake.reject("move_item", { code: "internal" });
    await failed;
    expect(controller.store.columnIds(doing)).toEqual(["tsk_6", "tsk_7"]);
    // A drop inside the range places the card at once, and a page leaves it there.
    const inside = controller.move("tsk_7" as ItemId, doing, { before: "tsk_6" });
    expect(controller.store.columnIds(doing)).toEqual(["tsk_7", "tsk_6"]);
    loading = controller.loadMore(doing);
    fake.resolve("list_items", page(boardA, 4, [full("tsk_8", doing, "a6V", 1)], "more"));
    await loading;
    expect(controller.store.columnIds(doing)).toEqual(["tsk_7", "tsk_6", "tsk_8"]);
    fake.resolve("move_item", { item: full("tsk_7", doing, "a4", 2), cursor: cursor(boardA, 4) });
    expect(await inside).toEqual({ ok: true });
    expect(controller.store.columnIds(doing)).toEqual(["tsk_7", "tsk_6", "tsk_8"]);
  });

  it("keeps the board's projects for the task view's filter, by version and with tombstones", async () => {
    const fake = deferredRpc();
    const controller = new BoardController(fake.rpc, "demo", { projectList: true });
    const loading = controller.load();
    fake.resolve("get_board_view", snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    await loading;
    const read = fake.calls.find((call) => call.method === "list_items");
    expect(read?.params).toMatchObject({ board: boardId, kind: "project" });

    // Events before the read's answer: a rename (newer) and a deletion.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("prj_1", planned, "a0", 2, { title: "Renamed" }), fields: ["title"] }));
    controller.applyEvent(event(boardA, 3, "item_deleted", { item_id: "prj_2", kind: "project", status_id: planned, version: 2 }));
    // Only a deletion proves a project gone, never absence from the list.
    expect(controller.store.projectGone("prj_2")).toBe(true);
    expect(controller.store.projectGone("prj_9")).toBe(false);
    fake.resolve("list_items", page(boardA, 1, [
      card("prj_1", planned, "a0", 1, { title: "Old name" }),
      card("prj_2", planned, "a1", 1, { title: "Deleted" }),
      card("prj_3", planned, "a2", 1, { title: "Third" }),
    ]));
    await flush();
    expect(controller.store.projects().map((p) => [p.id, p.title])).toEqual([["prj_1", "Renamed"], ["prj_3", "Third"]]);
    expect(controller.store.projectGone("prj_1")).toBe(false);
    expect(controller.store.projectGone("prj_9")).toBe(false);
    expect(controller.store.projectGone("prj_2")).toBe(true);
    controller.applyEvent(event(boardA, 4, "item_created", { item: card("prj_4", planned, "a3", 1, { title: "Fourth" }) }));
    expect(controller.store.project("prj_4")?.title).toBe("Fourth");
    expect(controller.store.columnIds(todo)).toEqual([]);
  });
});

describe("BoardController priority quick picker", () => {
  const written = (item: ItemCard, seq: number): unknown => ({ item, created: false, cursor: cursor(boardA, seq), replayed: false });
  const prioritized = async (): Promise<{ fake: ReturnType<typeof deferredRpc>; controller: BoardController; id: ItemId }> => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 }]));
    return { fake, controller, id: "tsk_1" as ItemId };
  };
  const shown = (controller: BoardController, id: ItemId): Pick<ItemCard, "priority" | "version"> | undefined => {
    const held = controller.store.card(id);
    return held && { priority: held.priority, version: held.version };
  };

  it("shows a set at once under its key; the newest version wins over it once it settles, in any order", async () => {
    const { fake, controller, id } = await prioritized();
    const setting = setPriority(controller, id, "high", "ui-key-1", shown(controller, id)?.version ?? 0);
    expect(shown(controller, id)).toEqual({ priority: "high", version: 1 });
    expect(fake.calls.find((call) => call.method === "update_item")).toMatchObject({ params: { item: id, priority: "high" }, meta: { idempotency_key: "ui-key-1" } });
    // The write's own event, then a competing newer one: the set stays shown while in flight.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_1", todo, "a0", 2, { priority: "high" }), fields: ["priority"] }));
    controller.applyEvent(event(boardA, 3, "item_updated", { item: card("tsk_1", todo, "a0", 3, { priority: "urgent" }), fields: ["priority"] }));
    expect(shown(controller, id)).toEqual({ priority: "high", version: 3 });
    // Its older answer settles it: the newer event's priority stands.
    fake.resolve("update_item", written(card("tsk_1", todo, "a0", 2, { priority: "high" }), 2));
    expect(await setting).toEqual({ ok: true });
    expect(shown(controller, id)).toEqual({ priority: "urgent", version: 3 });

    // An answer ahead of the stream applies; its late event, and an older one, change nothing.
    const again = setPriority(controller, id, "low", "ui-key-2", shown(controller, id)?.version ?? 0);
    fake.resolve("update_item", written(card("tsk_1", todo, "a0", 4, { priority: "low" }), 4));
    await again;
    controller.applyEvent(event(boardA, 4, "item_updated", { item: card("tsk_1", todo, "a0", 4, { priority: "low" }), fields: ["priority"] }));
    controller.applyEvent(event(boardA, 5, "item_updated", { item: card("tsk_1", todo, "a0", 3, { priority: "urgent" }), fields: ["priority"] }));
    expect(shown(controller, id)).toEqual({ priority: "low", version: 4 });
    // A later set of the same card takes over from an earlier one still in flight.
    const first = setPriority(controller, id, "medium", "ui-key-3", shown(controller, id)?.version ?? 0);
    const second = setPriority(controller, id, "urgent", "ui-key-4", shown(controller, id)?.version ?? 0);
    fake.resolve("update_item", written(card("tsk_1", todo, "a0", 5, { priority: "medium" }), 6));
    await first;
    expect(shown(controller, id)).toEqual({ priority: "urgent", version: 5 });
    fake.resolve("update_item", written(card("tsk_1", todo, "a0", 6, { priority: "urgent" }), 7));
    await second;
    expect(shown(controller, id)).toEqual({ priority: "urgent", version: 6 });
  });

  it("rolls a refused set back to the newest priority the board knows", async () => {
    const { fake, controller, id } = await prioritized();
    const refused = setPriority(controller, id, "high", "ui-key-1", shown(controller, id)?.version ?? 0);
    fake.reject("update_item", { code: "invalid_request", message: "no", retryable: false });
    expect(await refused).toMatchObject({ ok: false });
    expect(shown(controller, id)).toEqual({ priority: "none", version: 1 });
    // Another agent's change while the refused set was in flight is what shows after it.
    const raced = setPriority(controller, id, "urgent", "ui-key-2", shown(controller, id)?.version ?? 0);
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_1", todo, "a0", 2, { priority: "low" }), fields: ["priority"] }));
    expect(shown(controller, id)).toEqual({ priority: "urgent", version: 2 });
    fake.reject("update_item", { code: "conflict", message: "call join_board", details: { reason: "not_a_member", board: boardId }, retryable: false });
    expect(await raced).toMatchObject({ ok: false, notMember: true });
    expect(shown(controller, id)).toEqual({ priority: "low", version: 2 });
    expect(controller.store.member).toBe(false);
  });
});

describe("BoardController task relations (phase 16)", () => {
  const dup = "sts_dup" as StatusId;
  const of = (id: string, number: number, board_id = boardId) => ({ id, board_id, number });

  it("the duplicate chip follows the card by version: re-pointed, then its canonical deleted", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 10, [
      { status: status(todo, 0), items: [card("tsk_7", todo, "a0")], total: 1 },
      { status: { ...status(dup, 1), category: "done", role: "duplicate" }, items: [card("tsk_12", dup, "a0", 3, { duplicate_of: of("tsk_7", 7) })], total: 1 },
    ]));
    const store = controller.store;
    expect(store.card("tsk_12" as ItemId)?.duplicate_of).toEqual(of("tsk_7", 7));

    // Derived re-point (#7 was marked a duplicate of #3 on another board): the duplicate's card rides in its relations_changed.
    controller.applyEvent(event(boardA, 11, "relations_changed", {
      item_id: "tsk_12",
      item: card("tsk_12", dup, "a0", 4, { duplicate_of: of("tsk_3", 3, "brd_other") }),
      added: [{ kind: "duplicates", item: { id: "tsk_3", board_id: "brd_other", number: 3, title: "Canonical" } }],
      removed: [{ kind: "duplicates", item: { id: "tsk_7", board_id: boardId, number: 7, title: "Old" } }],
      reason: "repointed",
      derived: true,
    }));
    expect(store.card("tsk_12" as ItemId)?.duplicate_of).toEqual(of("tsk_3", 3, "brd_other"));
    // An older card (a page read before the re-point) never brings the old chip back.
    controller.store.applyFetchedItem(card("tsk_12", dup, "a0", 3, { duplicate_of: of("tsk_7", 7) }), cursor(boardA, 10));
    expect(store.card("tsk_12" as ItemId)?.duplicate_of).toEqual(of("tsk_3", 3, "brd_other"));

    // The canonical deleted (with its board): the duplicate stays in Duplicate, closed, without a chip.
    controller.applyEvent(event(boardA, 12, "relations_changed", {
      item_id: "tsk_12",
      item: card("tsk_12", dup, "a0", 5),
      removed: [{ kind: "duplicates", item: { id: "tsk_3", board_id: "brd_other", number: 3, title: "Canonical" } }],
      reason: "deleted",
      derived: true,
    }));
    expect(store.card("tsk_12" as ItemId)?.duplicate_of).toBeUndefined();
    expect(store.columnIds(dup)).toEqual(["tsk_12"]);
    // A replayed (older) event changes nothing.
    controller.applyEvent(event(boardA, 11, "relations_changed", { item_id: "tsk_12", item: card("tsk_12", dup, "a0", 4, { duplicate_of: of("tsk_3", 3, "brd_other") }), reason: "repointed" }));
    expect(store.card("tsk_12" as ItemId)?.duplicate_of).toBeUndefined();
  });

  it("a reopening move clears the chip; a reset reloads it from the snapshot", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 10, [
      { status: status(todo, 0), items: [card("tsk_7", todo, "a0")], total: 1 },
      { status: { ...status(dup, 1), category: "done", role: "duplicate" }, items: [card("tsk_12", dup, "a0", 3, { duplicate_of: of("tsk_7", 7) })], total: 1 },
    ]));
    controller.applyEvent(event(boardA, 11, "item_moved", {
      item: card("tsk_12", todo, "a1", 4),
      from_status: dup,
      changes: [{ field: "relations", removed: [{ kind: "duplicates", item: { id: "tsk_7", board_id: boardId, number: 7, title: "Canonical" } }] }],
    }));
    expect(controller.store.card("tsk_12" as ItemId)?.duplicate_of).toBeUndefined();
    expect(controller.store.total(dup)).toBe(0);

    // A reset: the snapshot is the truth (the task was marked again in the gap).
    const reset = controller.reset();
    fake.resolve("get_board_view", snapshot(boardA, 20, [
      { status: status(todo, 0), items: [card("tsk_7", todo, "a0")], total: 1 },
      { status: { ...status(dup, 1), category: "done", role: "duplicate" }, items: [card("tsk_12", dup, "a0", 6, { duplicate_of: of("tsk_7", 7) })], total: 1 },
    ]));
    await reset;
    expect(controller.store.card("tsk_12" as ItemId)?.duplicate_of).toEqual(of("tsk_7", 7));
  });
});

describe("BoardController a task moving to another board (phase 17)", () => {
  const webId = "brd_web";
  const webTodo = "sts_web_todo" as StatusId;
  const moved = (version: number, patch: Partial<ItemCard> = {}): ItemCard => card("tsk_3", webTodo, "z0", version, { board_id: webId, number: 42, ...patch });
  const boardChanged = (seq: number, item: ItemCard, departure: boolean, onBoard: string): EventEnvelope =>
    event(boardA, seq, "item_board_changed", {
      item,
      ...(departure ? { departure: true } : {}),
      from: { board_id: boardId, slug: "demo", number: 3 },
      to: { board_id: webId, slug: "web", number: 42 },
      changes: [
        { field: "board", from: { board_id: boardId, slug: "demo", number: 3 }, to: { board_id: webId, slug: "web", number: 42 } },
        { field: "status", from: { id: todo, name: "Todo", category: "active" }, to: { id: webTodo, name: "Todo", category: "active" } },
      ],
    }, onBoard);

  it("the departure drops the card from the source, the arrival adds it to the target, by version and seq", async () => {
    const fake = deferredRpc();
    const source = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 3, next: "more" },
      { status: status(doing, 1), items: [card("tsk_3", doing, "a0", 3)], total: 1 },
    ]));
    const webView: BoardView = {
      board: { ...board, id: webId, slug: "web" },
      cursor: cursor(boardA, 1),
      columns: [{ status: { ...status(webTodo, 0), board_id: webId }, items: [card("tsk_9", webTodo, "a0", 1, { board_id: webId, number: 9 })], total: 1 }],
    };
    const target = new BoardController(fake.rpc, "web");
    const loadingTarget = target.load();
    fake.resolve("get_board_view", webView);
    await loadingTarget;

    // A source page read before the move is in flight when the departure lands.
    const paging = source.loadMore(todo);
    // The departure: the card leaves the column it had on the daemon (the status change's `from`).
    source.applyEvent(boardChanged(5, moved(4), true, boardId));
    expect(source.store.card("tsk_3" as ItemId)).toBeUndefined();
    expect(source.store.columnIds(doing)).toEqual([]);
    expect(source.store.total(doing)).toBe(1);
    expect(source.store.total(todo)).toBe(2);
    // Replayed, it changes nothing; the older page and an older fetched card never bring it back.
    source.applyEvent(boardChanged(5, moved(4), true, boardId));
    fake.resolve("list_items", page(boardA, 1, [card("tsk_3", todo, "a1", 2)]));
    await paging;
    source.store.applyFetchedItem(card("tsk_3", doing, "a0", 3), cursor(boardA, 4));
    expect(source.store.card("tsk_3" as ItemId)).toBeUndefined();
    expect(source.store.total(todo)).toBe(2);
    // An answer read through the old number's alias (the card on the target) is not this board's.
    source.store.applyFetchedItem(moved(4), cursor(boardA, 6));
    expect(source.store.card("tsk_3" as ItemId)).toBeUndefined();

    // The arrival: the card comes in at the bottom of its new column, counted once.
    target.applyEvent(boardChanged(6, moved(4), false, webId));
    expect(target.store.columnIds(webTodo)).toEqual(["tsk_9", "tsk_3"]);
    expect(target.store.total(webTodo)).toBe(2);
    expect(target.store.card("tsk_3" as ItemId)?.number).toBe(42);
    target.applyEvent(boardChanged(6, moved(4), false, webId));
    target.applyEvent(event(boardA, 7, "item_updated", { item: moved(4), fields: [] }));
    expect(target.store.total(webTodo)).toBe(2);

    // Moved back: a new number on the source, at a newer version; the target drops it.
    const back = card("tsk_3", todo, "z1", 5, { number: 4 });
    const backChanges = (seq: number, departure: boolean, onBoard: string): EventEnvelope =>
      event(boardA, seq, "item_board_changed", {
        item: back,
        ...(departure ? { departure: true } : {}),
        from: { board_id: webId, slug: "web", number: 42 },
        to: { board_id: boardId, slug: "demo", number: 4 },
        changes: [{ field: "status", from: { id: webTodo, name: "Todo", category: "active" }, to: { id: todo, name: "Todo", category: "active" } }],
      }, onBoard);
    target.applyEvent(backChanges(8, true, webId));
    expect(target.store.columnIds(webTodo)).toEqual(["tsk_9"]);
    expect(target.store.total(webTodo)).toBe(1);
    source.applyEvent(backChanges(9, false, boardId));
    expect(source.store.card("tsk_3" as ItemId)?.number).toBe(4);
    expect(source.store.total(todo)).toBe(3);
  });

  it("the arrival counts the card once whether a page fetched after the move holds it first or not", async () => {
    const fake = deferredRpc();
    const webView: BoardView = {
      board: { ...board, id: webId, slug: "web" },
      cursor: cursor(boardA, 1),
      columns: [{ status: { ...status(webTodo, 0), board_id: webId }, items: [card("tsk_9", webTodo, "a0", 1, { board_id: webId, number: 9 })], total: 2, next: "more" }],
    };
    const target = new BoardController(fake.rpc, "web");
    const loadingTarget = target.load();
    fake.resolve("get_board_view", webView);
    await loadingTarget;

    // Cached first: a page read after the move holds the card before its arrival row lands.
    const paging = target.loadMore(webTodo);
    fake.resolve("list_items", page(boardA, 6, [card("tsk_8", webTodo, "b0", 1, { board_id: webId, number: 8 }), moved(4)]));
    await paging;
    expect(target.store.card("tsk_3" as ItemId)?.number).toBe(42);
    expect(target.store.total(webTodo)).toBe(2);
    target.applyEvent(boardChanged(6, moved(4), false, webId));
    expect(target.store.total(webTodo)).toBe(3);
    // Replayed, it is not counted again.
    target.applyEvent(boardChanged(6, moved(4), false, webId));
    expect(target.store.total(webTodo)).toBe(3);
    expect(target.store.columnIds(webTodo).filter((id) => id === "tsk_3")).toHaveLength(1);
  });
});

describe("BoardController label catalog", () => {
  it("renders from the snapshot's catalog and follows label events", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { labels: ["lbl_bug", "lbl_ui"] })], total: 1 },
    ], [label("lbl_ui", "ui", 1, { color: "#2f86d6" }), label("lbl_bug", "Bug", 1, { color: "#d64545" })]));
    const changes: Array<{ labels: boolean; cards: string[] }> = [];
    controller.store.subscribe((change) => changes.push({ labels: change.labels, cards: [...change.cards] }));
    expect(controller.store.labels().map((l) => l.name)).toEqual(["Bug", "ui"]);

    controller.applyEvent(event(boardA, 2, "label_created", { label: label("lbl_new", "Alpha") }));
    controller.applyEvent(event(boardA, 3, "label_updated", { label: label("lbl_ui", "frontend", 2, { color: "#7c5cdb" }) }));
    // A replay of an older version changes nothing.
    controller.applyEvent(event(boardA, 4, "label_updated", { label: label("lbl_ui", "ui", 1) }));
    expect(controller.store.label("lbl_ui")).toMatchObject({ name: "frontend", color: "#7c5cdb", version: 2 });
    expect(controller.store.labels().map((l) => l.name)).toEqual(["Alpha", "Bug", "frontend"]);
    expect(changes.slice(0, 2).every((change) => change.labels)).toBe(true);
    expect(changes[2]?.labels).toBe(false);

    // Deleting a label: one item_updated per item that carried it, then label_deleted.
    controller.applyEvent(event(boardA, 5, "item_updated", { item: card("tsk_1", todo, "a0", 2, { labels: ["lbl_ui"] }), fields: ["labels"] }));
    controller.applyEvent(event(boardA, 6, "label_deleted", { label_id: "lbl_bug" }));
    expect(controller.store.card("tsk_1" as ItemId)?.labels).toEqual(["lbl_ui"]);
    expect(controller.store.label("lbl_bug")).toBeUndefined();
    expect(changes[changes.length - 1]?.labels).toBe(true);
  });

  it("takes a label write's answer by version, and a label this view deleted stays gone (board settings)", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }], [label("lbl_ui", "ui", 2)]));
    // An answer newer than the held label replaces it; an older one (its event already applied) does not.
    controller.store.applyLabel(label("lbl_ui", "frontend", 3));
    controller.store.applyLabel(label("lbl_ui", "ui", 2));
    controller.store.applyLabel(label("lbl_new", "Alpha"));
    expect(controller.store.labels().map((l) => l.name)).toEqual(["Alpha", "frontend"]);
    // Deleted by this view's answer: a late update event from before the delete does not restore it.
    controller.store.dropLabel("lbl_new");
    controller.applyEvent(event(boardA, 2, "label_updated", { label: label("lbl_new", "Alpha", 2) }));
    controller.store.applyLabel(label("lbl_new", "Alpha", 3));
    expect(controller.store.label("lbl_new")).toBeUndefined();
    controller.applyEvent(event(boardA, 3, "label_deleted", { label_id: "lbl_new" }));
    expect(controller.store.labels().map((l) => l.name)).toEqual(["frontend"]);
  });

  it("a same-store reset snapshot reinstalls a deleted label, and its later updates apply (board settings)", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 5, [{ status: status(todo, 0), total: 0 }], [label("lbl_x", "x", 1)]));
    controller.applyEvent(event(boardA, 6, "label_deleted", { label_id: "lbl_x" }));
    expect(controller.store.label("lbl_x")).toBeUndefined();
    // A backup restore keeps the store id and rewinds: the stream resets and the snapshot has the label again.
    controller.applyEvent(event(boardA, 0, "reset", {}));
    fake.resolve("get_board_view", snapshot(boardA, 3, [{ status: status(todo, 0), total: 0 }], [label("lbl_x", "x", 1)]));
    await flush();
    expect(controller.store.label("lbl_x")?.name).toBe("x");
    controller.applyEvent(event(boardA, 4, "label_updated", { label: label("lbl_x", "renamed", 2) }));
    expect(controller.store.label("lbl_x")?.name).toBe("renamed");
  });

  it("counts a new timeline on a reset or another store, not on a reload within one (board settings)", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 5, [{ status: status(todo, 0), total: 0 }]));
    const start = controller.store.timeline;
    // A status event of the view's kind reloads the board: the same timeline.
    controller.applyEvent(event(boardA, 6, "status_created", { status: status(doing, 1) }));
    fake.resolve("get_board_view", snapshot(boardA, 6, [{ status: status(todo, 0), total: 0 }, { status: status(doing, 1), total: 0 }]));
    await flush();
    expect(controller.store.timeline).toBe(start);
    // A stream reset (a restore can rewind seqs in the same store): a new timeline.
    controller.applyEvent(event(boardA, 0, "reset", {}));
    fake.resolve("get_board_view", snapshot(boardA, 2, [{ status: status(todo, 0), total: 0 }]));
    await flush();
    expect(controller.store.timeline).toBe(start + 1);
    // A snapshot from another store: a new timeline too.
    const reset = controller.reset();
    fake.resolve("get_board_view", snapshot(boardB, 1, [{ status: status(todo, 0), total: 0 }]));
    await reset;
    expect(controller.store.timeline).toBe(start + 2);
  });

  it("starts an empty catalog when the snapshot omits it, and a reset replaces it", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    expect(controller.store.labels()).toEqual([]);
    controller.applyEvent(event(boardA, 2, "label_created", { label: label("lbl_x", "x") }));
    const reset = controller.reset();
    fake.resolve("get_board_view", snapshot(boardB, 1, [{ status: status(todo, 0), total: 0 }], [label("lbl_y", "y")]));
    await reset;
    expect(controller.store.labels().map((l) => l.id)).toEqual(["lbl_y"]);
  });
});

describe("BoardController membership and instructions", () => {
  const self = "agt_me";
  const member = (id: string) => ({ agent: { id, name: id }, joined_at: 1 });

  async function memberController(fake: ReturnType<typeof deferredRpc>): Promise<BoardController> {
    return loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0")], total: 1 },
      { status: status(doing, 1), total: 0 },
    ]), { self });
  }

  it("reads the signed-in agent's membership after the snapshot, stopping at the page that would list it", async () => {
    const fake = deferredRpc();
    const controller = await memberController(fake);
    expect(controller.store.member).toBeNull();
    expect(fake.calls.find((call) => call.method === "list_members")?.params).toMatchObject({ board: boardId });
    fake.resolve("list_members", { items: [member("agt_a"), member("agt_b")], next: "m2", cursor: cursor(boardA, 1) });
    await flush();
    fake.resolve("list_members", { items: [member("agt_c"), member("agt_zz")], next: "m3", cursor: cursor(boardA, 1) });
    await flush();
    // agt_zz sorts after agt_me: no later page can list it.
    expect(fake.calls.filter((call) => call.method === "list_members")).toHaveLength(0);
    expect(controller.store.member).toBe(false);

    // Joining elsewhere (another tab, an auto-join) arrives as an event.
    controller.applyEvent(event(boardA, 2, "member_joined", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
    expect(controller.store.member).toBe(true);
    controller.applyEvent(event(boardA, 3, "member_left", { board_id: boardId, agent: { id: "agt_other", name: "o" }, auto: false }));
    expect(controller.store.member).toBe(true);
  });

  it("a failed membership read is reported, not left silently unknown, until a retry reads it", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]), { self, roles: true });
    expect(controller.store.membershipFailed).toBe(false);
    fake.reject("list_members", { code: "unavailable", message: "busy", retryable: true });
    await flush();
    expect(controller.store.member).toBeNull();
    expect(controller.store.admin).toBeNull();
    expect(controller.store.membershipFailed).toBe(true);

    // Retry: checking again (no longer failed) until the answer says what the role is.
    controller.retryMembership();
    expect(controller.store.membershipFailed).toBe(false);
    fake.resolve("list_members", { items: [{ ...member(self), role: "admin" }], cursor: cursor(boardA, 1) });
    await flush();
    expect(controller.store.admin).toBe(true);
    expect(controller.store.membershipFailed).toBe(false);
  });

  it("a membership read that never reaches the agent's page counts as failed; one from a superseded load does not", async () => {
    const fake = deferredRpc();
    const controller = await memberController(fake);
    // Every page ends before agt_me: the page budget runs out without an answer.
    for (let page = 0; page < 10; page += 1) {
      fake.resolve("list_members", { items: [member(`agt_a${page}`)], next: `m${page + 1}`, cursor: cursor(boardA, 1) });
      await flush();
    }
    expect(controller.store.member).toBeNull();
    expect(controller.store.membershipFailed).toBe(true);

    // A reload supersedes a read in flight: its failure is not reported.
    controller.retryMembership();
    const reload = controller.reset();
    fake.resolve("get_board_view", snapshot(boardA, 2, [{ status: status(todo, 0), total: 0 }]));
    await reload;
    expect(fake.calls.filter((call) => call.method === "list_members")).toHaveLength(2);
    fake.reject("list_members", { code: "unavailable", message: "busy", retryable: true }, 0);
    await flush();
    expect(controller.store.membershipFailed).toBe(false);
    fake.resolve("list_members", { items: [member(self)], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.member).toBe(true);
    expect(controller.store.membershipFailed).toBe(false);
  });

  // PR #72 review run 2: a reset snapshot (stream reset, snapshot_required, a
  // 410) must not make a known admin's role unknown while it is re-read: the
  // settings page would close its editors and drop the draft.
  it("a reset snapshot of the same store keeps the known role until the re-read answers, and the re-read wins", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]), { self, roles: true });
    fake.resolve("list_members", { items: [{ ...member(self), role: "admin" }], cursor: cursor(boardA, 1) });
    await flush();
    expect(controller.store.admin).toBe(true);

    const timeline = controller.store.timeline;
    const reload = controller.reset();
    fake.resolve("get_board_view", snapshot(boardA, 5, [{ status: status(todo, 0), total: 0 }]));
    await reload;
    // A new timeline (seqs may have rewound), but the role is still the one known.
    expect(controller.store.timeline).toBe(timeline + 1);
    expect(controller.store.member).toBe(true);
    expect(controller.store.admin).toBe(true);
    expect(controller.store.membershipFailed).toBe(false);
    // The re-read is in flight; its answer (a demotion meanwhile) wins, whatever its seq.
    fake.resolve("list_members", { items: [{ ...member(self), role: "member" }], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.admin).toBe(false);
  });

  it("starts a new timeline and clears membership and role after lost access", () => {
    const store = new BoardStore(undefined, "task", self, true);
    store.applySnapshot(snapshot(boardA, 5, []));
    store.applyMembership(true, 5, "admin");
    const timeline = store.timeline;
    expect(store.member).toBe(true);
    expect(store.admin).toBe(true);

    store.applySnapshot(snapshot(boardA, 6, []), "unavailable");

    expect(store.timeline).toBe(timeline + 1);
    expect(store.member).toBeNull();
    expect(store.admin).toBeNull();
  });

  it("reports a hosted board loss and keeps its recovery mode through reset", async () => {
    const fake = deferredRpc();
    const onUnavailable = vi.fn();
    const controller = await loadedController(fake, snapshot(boardA, 1, []), { onUnavailable });
    const applied = vi.spyOn(controller.store, "applySnapshot");
    const losingAccess = controller.reset();
    fake.reject("get_board_view", { code: "not_found", message: "not found", retryable: false });
    await losingAccess;

    expect(onUnavailable).toHaveBeenCalledOnce();
    expect(controller.store.boardDeleted).toBe(false);
    expect(controller.store).toHaveProperty("boardUnavailable", true);
    expect(controller.isDisposed).toBe(false);

    const recovered = snapshot(boardA, 2, []);
    const retry = controller.reset();
    fake.resolve("get_board_view", recovered);
    await retry;

    expect(applied).toHaveBeenCalledExactlyOnceWith(recovered, "unavailable");
    expect(controller.store).toHaveProperty("boardUnavailable", false);
    controller.dispose();
  });

  it("requires fresh membership proof after a suspended grant recovers", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, []), { self, roles: true });
    fake.resolve("list_members", { items: [{ ...member(self), role: "admin" }], cursor: cursor(boardA, 1) });
    await flush();
    expect(controller.store.admin).toBe(true);

    controller.suspendGrant();
    const recovery = controller.reset();
    fake.resolve("get_board_view", snapshot(boardA, 2, []));
    await recovery;
    expect(controller.store.member).toBeNull();
    expect(controller.store.admin).toBeNull();

    fake.reject("list_members", unavailable);
    await flush();
    expect(controller.store.membershipFailed).toBe(true);
    expect(controller.store.admin).toBeNull();
    controller.retryMembership();
    fake.resolve("list_members", { items: [{ ...member(self), role: "member" }], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.member).toBe(true);
    expect(controller.store.admin).toBe(false);
    controller.dispose();
  });

  it("releases the board snapshot and its cards on grant suspension", async () => {
    const fake = deferredRpc();
    const task = card("tsk_1", todo, "a0", 1);
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [task], total: 1 },
    ]));
    expect(controller.store.card(task.id)).toBeDefined();
    controller.suspendGrant();
    expect(controller.store.board()).toBeNull();
    expect(controller.store.card(task.id)).toBeUndefined();
    expect(controller.store.columnIds(todo)).toEqual([]);
    expect(controller.store.cursor).toBeNull();
    expect(controller.isDisposed).toBe(false);
    controller.dispose();
  });

  it("a reset snapshot's failed re-read is reported; another store's snapshot forgets the role", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]), { self, roles: true });
    fake.resolve("list_members", { items: [{ ...member(self), role: "admin" }], cursor: cursor(boardA, 1) });
    await flush();

    let reload = controller.reset();
    fake.resolve("get_board_view", snapshot(boardA, 2, [{ status: status(todo, 0), total: 0 }]));
    await reload;
    fake.reject("list_members", { code: "unavailable", message: "busy", retryable: true });
    await flush();
    // The store reports the failure: the carried role is unconfirmed. The role
    // itself is still held (`admin` stays true), so a view must check
    // `membershipFailed` before trusting it (the settings page turns
    // read-only with Retry; board-settings.spec.ts covers that).
    expect(controller.store.membershipFailed).toBe(true);
    expect(controller.store.admin).toBe(true);
    controller.retryMembership();
    // Not failed while the retry is in flight.
    expect(controller.store.membershipFailed).toBe(false);
    fake.resolve("list_members", { items: [{ ...member(self), role: "admin" }], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.membershipFailed).toBe(false);
    expect(controller.store.admin).toBe(true);

    reload = controller.reset();
    fake.resolve("get_board_view", snapshot(boardB, 1, [{ status: status(todo, 0), total: 0 }]));
    await reload;
    expect(controller.store.member).toBeNull();
    expect(controller.store.admin).toBeNull();
  });

  it("drops a membership read older than a membership event", async () => {
    const fake = deferredRpc();
    const controller = await memberController(fake);
    controller.applyEvent(event(boardA, 3, "member_joined", { board_id: boardId, agent: { id: self, name: "me" }, auto: true }));
    // The read was answered as of seq 2, before the join.
    fake.resolve("list_members", { items: [member("agt_a")], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.member).toBe(true);
  });

  it("a not_a_member refusal restores the card, shows the join prompt and fetches nothing", async () => {
    const fake = deferredRpc();
    const controller = await memberController(fake);
    fake.resolve("list_members", { items: [member(self)], cursor: cursor(boardA, 1) });
    await flush();
    expect(controller.store.member).toBe(true);
    const moving = controller.move("tsk_1" as ItemId, doing, "top");
    fake.reject("move_item", { code: "conflict", message: "call join_board", details: { reason: "not_a_member", board: boardId }, retryable: false });
    const result = await moving;
    expect(result).toMatchObject({ ok: false, conflict: true, notMember: true });
    expect(controller.store.member).toBe(false);
    expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    expect(controller.store.total(doing)).toBe(0);
    expect(fake.calls.filter((call) => call.method === "get_item")).toHaveLength(0);
  });

  it("a not_a_member refusal older than a membership event keeps the newer join", async () => {
    const fake = deferredRpc();
    const controller = await memberController(fake);
    fake.resolve("list_members", { items: [], cursor: cursor(boardA, 1) });
    await flush();
    expect(controller.store.member).toBe(false);
    const moving = controller.move("tsk_1" as ItemId, doing, "top");
    // The daemon refused the move, then the agent joined (another tab); the
    // join's event reaches the view before the move's answer.
    controller.applyEvent(event(boardA, 2, "member_joined", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
    fake.reject("move_item", { code: "conflict", message: "call join_board", details: { reason: "not_a_member", board: boardId }, retryable: false });
    const result = await moving;
    expect(result).toMatchObject({ ok: false, notMember: true });
    expect(controller.store.member).toBe(true);
  });

  it("joins with join_board, taking the membership and the instructions from its result", async () => {
    const fake = deferredRpc();
    const controller = await memberController(fake);
    fake.resolve("list_members", { items: [], cursor: cursor(boardA, 1) });
    await flush();
    expect(controller.store.member).toBe(false);
    const joining = controller.join();
    expect(fake.calls.find((call) => call.method === "join_board")?.params).toEqual({ board: boardId });
    fake.resolve("join_board", {
      board: { ...board, version: 2, instructions: "Review gates apply.", instructions_version: 2 },
      task_statuses: [], project_statuses: [], cursor: cursor(boardA, 2), replayed: false,
    });
    await joining;
    expect(controller.store.member).toBe(true);
    expect(controller.store.board()).toMatchObject({ instructions: "Review gates apply.", instructions_version: 2 });
    // The join's own event follows on the stream; it changes nothing.
    controller.applyEvent(event(boardA, 2, "member_joined", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
    expect(controller.store.member).toBe(true);
  });

  it("re-pulls the board when an event says its instructions changed", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    const { instructions: _text, ...summary } = board;
    controller.applyEvent(event(boardA, 2, "board_updated", { board: { ...summary, version: 2, instructions_version: 2 }, fields: ["instructions"], instructions_version: 2 }));
    expect(controller.store.board()).toMatchObject({ instructions_version: 2, instructions: board.instructions });
    expect(fake.calls.find((call) => call.method === "get_board")?.params).toEqual({ board: boardId });
    fake.resolve("get_board", { board: { ...board, version: 2, instructions: "New process.", instructions_version: 2 }, task_statuses: [], project_statuses: [], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.board()?.instructions).toBe("New process.");

    // A rename alone keeps the text and asks for nothing.
    controller.applyEvent(event(boardA, 3, "board_updated", { board: { ...summary, name: "Renamed", version: 3, instructions_version: 2 }, fields: ["name"], instructions_version: 2 }));
    expect(controller.store.board()).toMatchObject({ name: "Renamed", instructions: "New process." });
    expect(fake.calls.filter((call) => call.method === "get_board")).toHaveLength(0);
  });

  it("retries a failed instructions re-read with backoff while the text is stale", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]), { now: time.now, setTimer: time.setTimer });
    const { instructions: _text, ...summary } = board;
    controller.applyEvent(event(boardA, 2, "board_updated", { board: { ...summary, version: 2, instructions_version: 2 }, fields: ["instructions"], instructions_version: 2 }));
    expect(controller.store.instructionsStale()).toBe(true);
    fake.reject("get_board", unavailable);
    await flush();
    expect(fake.calls.filter((call) => call.method === "get_board")).toHaveLength(0);
    expect(controller.store.instructionsStale()).toBe(true);
    time.advance(1_000);
    await flush();
    expect(fake.calls.filter((call) => call.method === "get_board")).toHaveLength(1);
    fake.resolve("get_board", { board: { ...board, version: 2, instructions: "New process.", instructions_version: 2 }, task_statuses: [], project_statuses: [], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.board()?.instructions).toBe("New process.");
    expect(controller.store.instructionsStale()).toBe(false);
    expect(time.pending()).toBe(0);
  });

  it("does not retry an instructions re-read the daemon refused for good", async () => {
    const fake = deferredRpc();
    const time = manualTime();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]), { now: time.now, setTimer: time.setTimer });
    const { instructions: _text, ...summary } = board;
    controller.applyEvent(event(boardA, 2, "board_updated", { board: { ...summary, version: 2, instructions_version: 2 }, fields: ["instructions"], instructions_version: 2 }));
    fake.reject("get_board", { code: "unauthorized", message: "token revoked", retryable: false });
    await flush();
    expect(time.pending()).toBe(0);
  });

  it("keeps the new instructions from a read that a rename overtook", async () => {
    const fake = deferredRpc();
    const controller = await loadedController(fake, snapshot(boardA, 1, [{ status: status(todo, 0), total: 0 }]));
    const { instructions: _text, ...summary } = board;
    controller.applyEvent(event(boardA, 2, "board_updated", { board: { ...summary, version: 2, instructions_version: 2 }, fields: ["instructions"], instructions_version: 2 }));
    expect(fake.calls.find((call) => call.method === "get_board")?.params).toEqual({ board: boardId });
    // A rename lands while the re-pull is in flight; it asks for nothing more.
    controller.applyEvent(event(boardA, 3, "board_updated", { board: { ...summary, name: "Renamed", version: 3, instructions_version: 2 }, fields: ["name"], instructions_version: 2 }));
    fake.resolve("get_board", { board: { ...board, version: 2, instructions: "New process.", instructions_version: 2 }, task_statuses: [], project_statuses: [], cursor: cursor(boardA, 2) });
    await flush();
    expect(controller.store.board()).toMatchObject({ name: "Renamed", version: 3, instructions: "New process.", instructions_version: 2 });

    // A read older than the held instructions version changes nothing.
    controller.store.applyBoard({ ...board, version: 1, instructions: "Old process.", instructions_version: 1 });
    expect(controller.store.board()?.instructions).toBe("New process.");
  });

  describe("board roles (board.roles)", () => {
    const owner = { id: "agt_owner", name: "owner" };
    const ownerOnly = (current: typeof owner | null) => ({
      code: "conflict",
      message: "only the owner or a board admin can move it",
      details: { reason: "owner_only", owner: current },
      retryable: false,
    });

    async function roleController(fake: ReturnType<typeof deferredRpc>, role: "admin" | "member"): Promise<BoardController> {
      const controller = await loadedController(fake, snapshot(boardA, 1, [
        { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { owner })], total: 1 },
        { status: status(doing, 1), total: 0 },
      ]), { self, roles: true });
      fake.resolve("list_members", { items: [{ ...member(self), role }], cursor: cursor(boardA, 1) });
      await flush();
      return controller;
    }

    it("an owner_only refusal restores the card, names the owner, marks the agent a non-admin and re-reads the item", async () => {
      const fake = deferredRpc();
      // Unknown role: the admin-only controls stay offered, the daemon decides.
      const controller = await loadedController(fake, snapshot(boardA, 1, [
        { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { owner })], total: 1 },
        { status: status(doing, 1), total: 0 },
      ]), { self, roles: true });
      expect(controller.store.admin).toBeNull();
      const moving = controller.move("tsk_1" as ItemId, doing, "top");
      expect(controller.store.columnIds(doing)).toEqual(["tsk_1"]);
      fake.reject("move_item", ownerOnly(owner));
      await flush();
      expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
      expect(controller.store.columnIds(doing)).toEqual([]);
      expect(controller.store.total(todo)).toBe(1);
      expect(controller.store.total(doing)).toBe(0);
      expect(controller.store.isPending("tsk_1" as ItemId)).toBe(false);
      expect(controller.store.admin).toBe(false);
      // The item may have changed hands: it is re-read like any conflict.
      expect(fake.calls.find((call) => call.method === "get_item")?.params).toEqual({ item: "tsk_1" });
      fake.resolve("get_item", { item: card("tsk_1", todo, "a0", 2, { owner: { id: "agt_new", name: "new" } }), cursor: cursor(boardA, 2) });
      const result = await moving;
      expect(result).toMatchObject({ ok: false, conflict: true, notMember: false, ownerOnly: { owner } });
      expect(controller.store.card("tsk_1" as ItemId)).toMatchObject({ version: 2, owner: { id: "agt_new" }, status_id: todo });

      // An unowned item: the refusal names no owner.
      const again = controller.move("tsk_1" as ItemId, doing, "top");
      fake.reject("move_item", ownerOnly(null));
      await flush();
      fake.resolve("get_item", { item: card("tsk_1", todo, "a0", 2), cursor: cursor(boardA, 2) });
      expect(await again).toMatchObject({ ok: false, ownerOnly: { owner: null } });
      expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);
    });

    it("follows the role and the move policy by seq, and an owner_only refusal older than a promotion keeps the admin", async () => {
      const fake = deferredRpc();
      const controller = await roleController(fake, "member");
      expect(controller.store.admin).toBe(false);
      expect(controller.store.movePolicy).toBe("any");
      const { instructions: _text, ...summary } = board;
      controller.applyEvent(event(boardA, 2, "board_updated", { board: { ...summary, version: 2, move_policy: "owner" }, fields: ["move_policy"], instructions_version: 1 }));
      expect(controller.store.movePolicy).toBe("owner");
      expect(fake.calls.filter((call) => call.method === "get_board")).toHaveLength(0);

      const moving = controller.move("tsk_1" as ItemId, doing, "top");
      // Promoted (another admin, or the last admin's expiry) before the refusal's answer arrives.
      controller.applyEvent(event(boardA, 3, "member_role_changed", { board_id: boardId, agent: { id: self, name: "me" }, role: "admin", previous_role: "member", auto: true }));
      expect(controller.store.admin).toBe(true);
      fake.reject("move_item", ownerOnly(owner));
      await flush();
      fake.resolve("get_item", { item: card("tsk_1", todo, "a0", 1, { owner }), cursor: cursor(boardA, 3) });
      expect(await moving).toMatchObject({ ok: false, ownerOnly: { owner } });
      expect(controller.store.admin).toBe(true);
      expect(controller.store.columnIds(todo)).toEqual(["tsk_1"]);

      // Someone else's role change is not ours; our demotion is.
      controller.applyEvent(event(boardA, 4, "member_role_changed", { board_id: boardId, agent: { id: "agt_other", name: "o" }, role: "member", previous_role: "admin", auto: false }));
      expect(controller.store.admin).toBe(true);
      controller.applyEvent(event(boardA, 5, "member_role_changed", { board_id: boardId, agent: { id: self, name: "me" }, role: "member", previous_role: "admin", auto: false }));
      expect(controller.store.admin).toBe(false);
      // Leaving and joining again is a plain member.
      controller.applyEvent(event(boardA, 6, "member_left", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
      controller.applyEvent(event(boardA, 7, "member_joined", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
      expect(controller.store.member).toBe(true);
      expect(controller.store.admin).toBe(false);
    });

    it("a role-less join_board answer does not hide an older promotion still in the stream", async () => {
      const fake = deferredRpc();
      const controller = await roleController(fake, "member");
      expect(controller.store.admin).toBe(false);
      // A no-op join (already a member) answers at cursor 13 and states no role;
      // a promotion at seq 12 is still on its way down the stream.
      const joining = controller.join();
      fake.resolve("join_board", { board, cursor: cursor(boardA, 13) });
      await joining;
      expect(controller.store.member).toBe(true);
      controller.applyEvent(event(boardA, 12, "member_role_changed", { board_id: boardId, agent: { id: self, name: "me" }, role: "admin", previous_role: "member", auto: false }));
      expect(controller.store.admin).toBe(true);
      // Membership knowledge stays at the join: an older leave does not apply.
      controller.applyEvent(event(boardA, 11, "member_left", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
      expect(controller.store.member).toBe(true);
      expect(controller.store.admin).toBe(true);
    });

    it("without board.roles knows no role, so nothing is hidden", async () => {
      const fake = deferredRpc();
      const controller = await memberController(fake);
      fake.resolve("list_members", { items: [member(self)], cursor: cursor(boardA, 1) });
      await flush();
      controller.applyEvent(event(boardA, 2, "member_joined", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
      expect(controller.store.member).toBe(true);
      expect(controller.store.admin).toBeNull();
      // Not a member any more (an item owner who left): still unknown, so the
      // purge stays offered to the owner and the daemon decides.
      controller.applyEvent(event(boardA, 3, "member_left", { board_id: boardId, agent: { id: self, name: "me" }, auto: false }));
      expect(controller.store.member).toBe(false);
      expect(controller.store.admin).toBeNull();
    });
  });

  it("skips list_members when the snapshot carries viewer_role", async () => {
    const fake = deferredRpc();
    const controller = new BoardController(fake.rpc, "demo", { self, roles: true });
    const loading = controller.load();
    fake.resolve("get_board_view", { ...snapshot(boardA, 5, [{ status: status(todo, 0), total: 0 }]), viewer_role: "admin" });
    await loading;
    // No list_members call should have been queued.
    expect(fake.calls.filter((call) => call.method === "list_members")).toHaveLength(0);
    expect(controller.store.member).toBe(true);
    expect(controller.store.admin).toBe(true);
  });

  it("falls back to list_members when viewer_role is absent", async () => {
    const fake = deferredRpc();
    const controller = new BoardController(fake.rpc, "demo", { self, roles: true });
    const loading = controller.load();
    // Snapshot without viewer_role (older daemon).
    fake.resolve("get_board_view", snapshot(boardA, 5, [{ status: status(todo, 0), total: 0 }]));
    await loading;
    expect(fake.calls.filter((call) => call.method === "list_members")).toHaveLength(1);
    fake.resolve("list_members", { items: [{ ...member(self), role: "member" }], cursor: cursor(boardA, 5) });
    await flush();
    expect(controller.store.member).toBe(true);
    expect(controller.store.admin).toBe(false);
  });

  it("keeps a carried role unconfirmed through an ordinary same-timeline reload", async () => {
    const fake = deferredRpc();
    const initial = snapshot(boardA, 5, [{ status: status(todo, 0), total: 0 }]);
    const controller = await loadedController(fake, { ...initial, viewer_role: "admin" }, { self, roles: true });
    const { store } = controller;
    const timeline = store.timeline;
    expect(store.membershipConfirmed).toBe(true);

    controller.applyEvent(event(boardA, 6, "status_created", { status: status(doing, 1) }));
    fake.resolve("get_board_view", snapshot(boardA, 6, [{ status: status(todo, 0), total: 0 }, { status: status(doing, 1), total: 0 }]));
    await flush();
    expect(store.timeline).toBe(timeline);
    expect(store.membershipMark).toBe(5);
    expect(store.admin).toBe(true);
    expect(store.membershipConfirmed).toBe(false);

    fake.reject("list_members", { code: "unavailable", message: "busy", retryable: true });
    await flush();
    expect(store.membershipFailed).toBe(true);
    controller.retryMembership();
    expect(store.membershipConfirmed).toBe(false);
    fake.resolve("list_members", { items: [{ ...member(self), role: "admin" }], cursor: cursor(boardA, 6) });
    await flush();
    expect(store.membershipConfirmed).toBe(true);
    controller.dispose();
  });

  it("a later member_role_changed event beats a snapshot viewer_role at an earlier seq", async () => {
    const fake = deferredRpc();
    const controller = new BoardController(fake.rpc, "demo", { self, roles: true });
    const loading = controller.load();
    // Snapshot at seq 5 says member; a promotion at seq 7 arrives after.
    fake.resolve("get_board_view", { ...snapshot(boardA, 5, [{ status: status(todo, 0), total: 0 }]), viewer_role: "member" });
    await loading;
    expect(controller.store.admin).toBe(false);
    controller.applyEvent(event(boardA, 7, "member_role_changed", { board_id: boardId, agent: { id: self, name: "me" }, role: "admin", previous_role: "member", auto: false }));
    expect(controller.store.admin).toBe(true);
  });
});

describe("PresenceCache (phase 14: presence_rev ordering and recovery)", () => {
  const active: Presence = { state: "active" };
  const idle = (at: number): Presence => ({ state: "inactive", last_seen_at: at });
  const frame = (id: string, presence: Presence, counter: number, incarnation = "inc_1"): PresenceFrame => ({
    agent: { id, name: id },
    presence,
    presence_rev: { incarnation, counter },
  });
  const snap = (items: Array<[string, Presence]>, counter: number, incarnation = "inc_1"): PresenceResult => ({
    items: items.map(([agent, presence]) => ({ agent, presence })),
    presence_rev: { incarnation, counter },
  });
  /** A cache whose flushes run when the test says. */
  function manual(fake: ReturnType<typeof deferredRpc>): { cache: PresenceCache; flush: () => void } {
    let pending: (() => void) | null = null;
    const cache = new PresenceCache(fake.rpc, { schedule: (run) => (pending = run), retry: () => undefined });
    return { cache, flush: () => { const run = pending; pending = null; run?.(); } };
  }
  const settle = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0));
  const asked = (fake: ReturnType<typeof deferredRpc>): string[][] =>
    fake.calls.filter((call) => call.method === "get_presence").map((call) => (call.params as { agents: string[] }).agents);

  it("holds frames until the snapshot lands, then keeps the newest by counter", async () => {
    const fake = deferredRpc();
    const { cache, flush } = manual(fake);
    cache.want(["agt_a", "agt_b"]);
    cache.resync(); // the stream connected
    flush();
    expect(asked(fake)).toEqual([["agt_a", "agt_b"]]);
    // Frames racing the snapshot: one older than it, one newer.
    cache.frame(frame("agt_a", idle(60_000), 4));
    cache.frame(frame("agt_b", active, 9));
    expect(cache.get("agt_a")).toBeUndefined();
    expect(cache.isSyncing).toBe(true);
    fake.resolve("get_presence", snap([["agt_a", active], ["agt_b", idle(0)]], 7));
    await settle();
    expect(cache.isSyncing).toBe(false);
    expect(cache.get("agt_a")).toEqual(active); // the frame at 4 is older than the snapshot at 7
    expect(cache.get("agt_b")).toEqual(active); // the frame at 9 is newer
    // Live: an older or equal counter never wins, a newer one does.
    cache.frame(frame("agt_b", idle(1), 9));
    cache.frame(frame("agt_b", idle(2), 8));
    expect(cache.get("agt_b")).toEqual(active);
    cache.frame(frame("agt_b", idle(3), 10));
    expect(cache.get("agt_b")).toEqual(idle(3));
    expect(cache.revOf("agt_b")).toEqual({ incarnation: "inc_1", counter: 10 });
  });

  it("hydrates distinct ids in batches of at most 200, one request per id at a time", async () => {
    const fake = deferredRpc();
    const { cache, flush } = manual(fake);
    const ids = Array.from({ length: 450 }, (_, i) => `agt_${i}`);
    cache.want(ids);
    cache.want(ids.slice(0, 10)); // repeats coalesce
    flush();
    const batches = asked(fake);
    expect(batches.map((batch) => batch.length)).toEqual([PRESENCE_BATCH, PRESENCE_BATCH, 50]);
    expect(new Set(batches.flat()).size).toBe(450);
    cache.want(ids); // in flight: not asked again
    flush();
    expect(asked(fake)).toHaveLength(3);
    // An id the daemon omits (unknown) is not asked again until a resync.
    fake.resolve("get_presence", snap(batches[0]!.slice(1).map((id) => [id, active]), 3));
    await settle();
    cache.want([batches[0]![0]!]);
    flush();
    expect(asked(fake)).toHaveLength(2); // only the two batches still pending
  });

  it("hydrates a display seed that arrives after the initial snapshot", async () => {
    const fake = deferredRpc();
    const { cache, flush } = manual(fake);
    cache.resync();
    flush();
    expect(cache.isSyncing).toBe(false);

    cache.seed([{ id: "agt_late", presence: idle(10) }]);
    expect(cache.get("agt_late")).toEqual(idle(10));
    flush();
    expect(asked(fake)).toEqual([["agt_late"]]);

    fake.resolve("get_presence", snap([["agt_late", active]], 4));
    await settle();
    expect(cache.get("agt_late")).toEqual(active);
    expect(cache.revOf("agt_late")).toEqual({ incarnation: "inc_1", counter: 4 });
  });

  it("re-snapshots every wanted id on another incarnation and after a reset or reconnect", async () => {
    const fake = deferredRpc();
    const { cache, flush } = manual(fake);
    cache.want(["agt_a"]);
    cache.resync();
    flush();
    fake.resolve("get_presence", snap([["agt_a", active]], 50));
    await settle();
    // A restarted daemon numbers from 1: its rev is not comparable, so the
    // frame is held and everything wanted is read again.
    cache.frame(frame("agt_a", idle(5), 1, "inc_2"));
    expect(cache.get("agt_a")).toEqual(active);
    flush();
    expect(asked(fake)).toEqual([["agt_a"]]);
    fake.resolve("get_presence", snap([["agt_a", idle(4)]], 1, "inc_2"));
    await settle();
    expect(cache.incarnation).toBe("inc_2");
    // The held frame at counter 1 is the same state as the snapshot at 1: the snapshot stands.
    expect(cache.get("agt_a")).toEqual(idle(4));
    cache.frame(frame("agt_a", active, 2, "inc_2"));
    expect(cache.get("agt_a")).toEqual(active);

    // A reset (or a reconnect) re-reads; frames from before it are covered and dropped.
    cache.resync();
    cache.frame(frame("agt_a", idle(9), 3, "inc_2"));
    flush();
    expect(asked(fake)).toEqual([["agt_a"]]);
    fake.resolve("get_presence", snap([["agt_a", active]], 2, "inc_2"));
    await settle();
    expect(cache.get("agt_a")).toEqual(idle(9)); // held after the resync, newer than the snapshot
  });

  it("never lets presence embedded in cards or events overwrite the cache", async () => {
    const fake = deferredRpc();
    const { cache, flush } = manual(fake);
    const owner = { id: "agt_o", name: "o" };
    const controller = await loadedController(fake, snapshot(boardA, 1, [
      { status: status(todo, 0), items: [card("tsk_1", todo, "a0", 1, { owner: { ...owner, presence: idle(0) } })], total: 1 },
    ]));
    // A card read seeds an id the cache does not know (and hydrates it).
    cache.seed([controller.store.card("tsk_1")!.owner!]);
    expect(cache.get(owner.id)).toEqual(idle(0));
    cache.resync();
    flush();
    fake.resolve("get_presence", snap([[owner.id, active]], 5));
    await settle();
    expect(cache.get(owner.id)).toEqual(active);
    // A later card (an event's, or a delayed page's) carries older presence: no effect.
    controller.applyEvent(event(boardA, 2, "item_updated", { item: card("tsk_1", todo, "a0", 2, { owner: { ...owner, presence: idle(1) } }), fields: ["title"] }));
    cache.seed([controller.store.card("tsk_1")!.owner!]);
    expect(cache.get(owner.id)).toEqual(active);

    // Frames never touch the board store: no card change, no seq, no cursor.
    const before = { card: controller.store.card("tsk_1"), seq: controller.store.lastSeq, cursor: controller.store.cursor };
    cache.frame(frame(owner.id, idle(2), 6));
    expect(cache.get(owner.id)).toEqual(idle(2));
    expect(controller.store.card("tsk_1")).toBe(before.card);
    expect(controller.store.lastSeq).toBe(before.seq);
    expect(controller.store.cursor).toBe(before.cursor);
    controller.dispose();
  });
});

describe("StatusSets (board settings: both kinds by seq, the optimistic reorder)", () => {
  const a = "sts_a" as StatusId;
  const b = "sts_b" as StatusId;
  const c = "sts_c" as StatusId;
  const ids = (sets: StatusSets, kind: ItemKind = "task"): string[] => sets.list(kind).map((s) => s.id);
  const set = (order: StatusId[], kind: ItemKind = "task"): Status[] => order.map((id, position) => status(id, position, kind));
  const reordered = (seq: number, order: StatusId[]): EventEnvelope => event(boardA, seq, "statuses_reordered", { kind: "task", statuses: set(order) });

  it("shows a reorder at once and keeps it over a competing event until its newer answer settles it", () => {
    const sets = new StatusSets();
    sets.applySet("task", set([a, b, c]), cursor(boardA, 5));
    const token = sets.beginReorder("task", [c, a, b]);
    expect(ids(sets)).toEqual([c, a, b]);
    expect(sets.reordering("task")).toBe(true);
    // Another admin's reorder lands first (seq 6): the pending order still shows.
    sets.applyEvent(reordered(6, [b, c, a]));
    expect(ids(sets)).toEqual([c, a, b]);
    // The daemon applied ours after it (seq 7): ours stands once the overlay goes.
    sets.applySet("task", set([c, a, b]), cursor(boardA, 7));
    sets.endReorder("task", token);
    expect(sets.reordering("task")).toBe(false);
    expect(ids(sets)).toEqual([c, a, b]);
    // A replay of the older event changes nothing.
    sets.applyEvent(reordered(6, [b, c, a]));
    expect(ids(sets)).toEqual([c, a, b]);
  });

  it("a newer competing reorder beats an older answer, and a refused reorder rolls back to the held order", () => {
    const sets = new StatusSets();
    sets.applySet("task", set([a, b, c]), cursor(boardA, 5));
    const first = sets.beginReorder("task", [c, a, b]);
    // Theirs was applied after ours (seq 8) and its event arrives before our answer (seq 7).
    sets.applyEvent(reordered(8, [b, c, a]));
    sets.applySet("task", set([c, a, b]), cursor(boardA, 7));
    sets.endReorder("task", first);
    expect(ids(sets)).toEqual([b, c, a]);
    // A refusal: the overlay goes and the held order shows.
    const second = sets.beginReorder("task", [a, b, c]);
    expect(ids(sets)).toEqual([a, b, c]);
    sets.endReorder("task", second);
    expect(ids(sets)).toEqual([b, c, a]);
    // A stale token (a reorder superseded by a newer one) leaves the newer overlay alone.
    const third = sets.beginReorder("task", [c, b, a]);
    sets.endReorder("task", second);
    expect(ids(sets)).toEqual([c, b, a]);
    sets.endReorder("task", third);
  });

  it("rows and deletions by seq: a delayed read neither restores a deleted status nor undoes a newer change", () => {
    const sets = new StatusSets();
    expect(sets.loaded("task")).toBe(false);
    sets.applySet("task", set([a, b]), cursor(boardA, 5));
    sets.applySet("project", set(["sts_p" as StatusId], "project"), cursor(boardA, 5));
    // A rename (event seq 6), then a read from before it (seq 4): the rename stays.
    sets.applyEvent(event(boardA, 6, "status_updated", { status: { ...status(a, 0), name: "Doing" } }));
    sets.applySet("task", set([a, b]), cursor(boardA, 4));
    expect(sets.list("task")[0]?.name).toBe("Doing");
    // b deleted (seq 7): neither an older create answer nor an older read brings it back.
    sets.applyEvent(event(boardA, 7, "status_deleted", { kind: "task", status_id: b, moved: 0 }));
    sets.applyRow(status(b, 1), cursor(boardA, 3));
    sets.applySet("task", set([a, b]), cursor(boardA, 6));
    expect(ids(sets)).toEqual([a]);
    // c created (event seq 9) before a read from seq 8 lands: the read does not drop it.
    sets.applyEvent(event(boardA, 9, "status_created", { status: status(c, 1) }));
    sets.applySet("task", set([a]), cursor(boardA, 8));
    expect(ids(sets)).toEqual([a, c]);
    // A status the newest read left out, answered from before that read, was deleted meanwhile.
    sets.applyRow(status("sts_x" as StatusId, 2), cursor(boardA, 7));
    expect(ids(sets)).toEqual([a, c]);
    // The project set is its own; another store's set starts a new timeline.
    expect(ids(sets, "project")).toEqual(["sts_p"]);
    sets.applyEvent(event(boardB, 1, "status_created", { status: status("sts_y" as StatusId, 0) }));
    expect(ids(sets)).toEqual([a, c]);
    sets.applySet("task", set([b]), cursor(boardB, 2));
    expect(ids(sets)).toEqual([b]);
    expect(sets.loaded("project")).toBe(false);
  });

  it("keeps status events that arrive before the first read, over that read's older set", () => {
    const sets = new StatusSets();
    // The page taps the stream before its get_board answers: a rename (seq 6), a
    // deletion (seq 7) and a project status (seq 8) land first.
    sets.applyEvent(event(boardA, 6, "status_updated", { status: { ...status(a, 0), name: "Doing" } }));
    sets.applyEvent(event(boardA, 7, "status_deleted", { kind: "task", status_id: b, moved: 0 }));
    sets.applyEvent(event(boardA, 8, "status_created", { status: status("sts_p2" as StatusId, 1, "project") }));
    // The read was answered from seq 5: it neither undoes the rename nor restores b,
    // and the project status created after it stays.
    sets.applySet("task", set([a, b, c]), cursor(boardA, 5));
    sets.applySet("project", set(["sts_p" as StatusId], "project"), cursor(boardA, 5));
    expect(ids(sets)).toEqual([a, c]);
    expect(sets.list("task")[0]?.name).toBe("Doing");
    expect(ids(sets, "project")).toEqual(["sts_p", "sts_p2"]);
  });

  it("renumbers the kind's positions on a deletion, as the daemon does, so an appended status lands last", () => {
    const sets = new StatusSets();
    const d = "sts_d" as StatusId;
    const e = "sts_e" as StatusId;
    sets.applySet("project", set([a, b, c, d], "project"), cursor(boardA, 5));
    // Two deletions: the daemon renumbers the rest to 0..n-1 and emits only status_deleted.
    sets.applyEvent(event(boardA, 6, "status_deleted", { kind: "project", status_id: a, moved: 0 }));
    sets.applyDeleted("project", b, cursor(boardA, 7));
    // The answer and the event of one deletion renumber once.
    sets.applyEvent(event(boardA, 7, "status_deleted", { kind: "project", status_id: b, moved: 0 }));
    // An appended create lands at the daemon's position, the count of the rest.
    sets.applyEvent(event(boardA, 8, "status_created", { status: status(e, 2, "project") }));
    expect(ids(sets, "project")).toEqual([c, d, e]);
    expect(sets.list("project").map((s) => s.position)).toEqual([0, 1, 2]);
    // A row known after the deletion already has its new position: a later deletion renumbers it once.
    sets.applyEvent(event(boardA, 9, "status_updated", { status: { ...status(d, 1, "project"), name: "Shipped" } }));
    sets.applyEvent(event(boardA, 10, "status_deleted", { kind: "project", status_id: c, moved: 0 }));
    expect(sets.list("project").map((s) => [s.id, s.position])).toEqual([[d, 0], [e, 1]]);
    // A deletion's answer (seq 12) that lands before an older rename event (seq 11):
    // the rename still applies, and the renamed status keeps its new place.
    sets.applyDeleted("project", d, cursor(boardA, 12));
    sets.applyEvent(event(boardA, 11, "status_updated", { status: { ...status(e, 1, "project"), name: "Live" } }));
    expect(sets.list("project").map((s) => [s.id, s.name, s.position])).toEqual([[e, "Live", 0]]);
  });

  it("keeps positions dense when deletions arrive out of seq order or before the first read", () => {
    const d = "sts_d" as StatusId;
    const e = "sts_e" as StatusId;
    const f = "sts_f" as StatusId;
    const places = (sets: StatusSets): Array<[string, number]> => sets.list("project").map((s) => [s.id, s.position]);
    // This page's delete of c answers (seq 8) before another admin's deletions of a (6) and b (7) arrive.
    const late = new StatusSets();
    late.applySet("project", set([a, b, c, d, e], "project"), cursor(boardA, 5));
    late.applyDeleted("project", c, cursor(boardA, 8));
    late.applyEvent(event(boardA, 6, "status_deleted", { kind: "project", status_id: a, moved: 0 }));
    late.applyEvent(event(boardA, 7, "status_deleted", { kind: "project", status_id: b, moved: 0 }));
    late.applyEvent(event(boardA, 8, "status_deleted", { kind: "project", status_id: c, moved: 0 }));
    expect(places(late)).toEqual([[d, 0], [e, 1]]);
    late.applyEvent(event(boardA, 9, "status_created", { status: status(f, 2, "project") }));
    expect(ids(late, "project")).toEqual([d, e, f]);
    // Deletions (6, 7) land before the first read, answered from seq 5; then a status
    // created after them (seq 8) at the daemon's position.
    const early = new StatusSets();
    early.applyEvent(event(boardA, 6, "status_deleted", { kind: "project", status_id: a, moved: 0 }));
    early.applyEvent(event(boardA, 7, "status_deleted", { kind: "project", status_id: b, moved: 0 }));
    early.applySet("project", set([a, b, c, d], "project"), cursor(boardA, 5));
    expect(places(early)).toEqual([[c, 0], [d, 1]]);
    early.applyEvent(event(boardA, 8, "status_created", { status: status(e, 2, "project") }));
    expect(ids(early, "project")).toEqual([c, d, e]);
    // The same with the create landing before that older read too.
    const mixed = new StatusSets();
    mixed.applyEvent(event(boardA, 6, "status_deleted", { kind: "project", status_id: a, moved: 0 }));
    mixed.applyEvent(event(boardA, 7, "status_deleted", { kind: "project", status_id: b, moved: 0 }));
    mixed.applyEvent(event(boardA, 8, "status_created", { status: status(e, 2, "project") }));
    mixed.applySet("project", set([a, b, c, d], "project"), cursor(boardA, 5));
    expect(places(mixed)).toEqual([[c, 0], [d, 1], [e, 2]]);
    // This page's own create answer (seq 8, at the daemon's position 2) lands before
    // the deletions (6, 7) it was numbered after: it goes after every held status.
    const own = new StatusSets();
    own.applySet("project", set([a, b, c, d], "project"), cursor(boardA, 5));
    own.applyRow(status(e, 2, "project"), cursor(boardA, 8));
    own.applyEvent(event(boardA, 6, "status_deleted", { kind: "project", status_id: a, moved: 0 }));
    own.applyEvent(event(boardA, 7, "status_deleted", { kind: "project", status_id: b, moved: 0 }));
    own.applyEvent(event(boardA, 8, "status_created", { status: status(e, 2, "project") }));
    expect(places(own)).toEqual([[c, 0], [d, 1], [e, 2]]);
    // This page's create answer (seq 7) lands before another client's earlier create
    // (seq 6): the stream's order places them, so x stays before e.
    const x = "sts_x" as StatusId;
    const ahead = new StatusSets();
    ahead.applySet("project", set([a, b, c, d], "project"), cursor(boardA, 5));
    ahead.applyRow(status(e, 5, "project"), cursor(boardA, 7));
    expect(ids(ahead, "project")).toEqual([a, b, c, d, e]);
    ahead.applyEvent(event(boardA, 6, "status_created", { status: status(x, 4, "project") }));
    expect(ids(ahead, "project")).toEqual([a, b, c, d, x, e]);
    ahead.applyEvent(event(boardA, 7, "status_created", { status: status(e, 5, "project") }));
    expect(places(ahead)).toEqual([[a, 0], [b, 1], [c, 2], [d, 3], [x, 4], [e, 5]]);
    // The same with a rename answer (seq 9) landing before e's create event: e keeps
    // the rename and still takes its place from its event.
    const renamed = new StatusSets();
    renamed.applySet("project", set([a, b, c, d], "project"), cursor(boardA, 5));
    renamed.applyRow(status(e, 5, "project"), cursor(boardA, 7));
    renamed.applyRow({ ...status(e, 5, "project"), name: "Shipped" }, cursor(boardA, 9));
    renamed.applyEvent(event(boardA, 6, "status_created", { status: status(x, 4, "project") }));
    renamed.applyEvent(event(boardA, 7, "status_created", { status: status(e, 5, "project") }));
    expect(renamed.list("project").map((s) => [s.id, s.name, s.position])).toEqual([[a, a, 0], [b, b, 1], [c, c, 2], [d, d, 3], [x, x, 4], [e, "Shipped", 5]]);
  });

  it("a timeline reset (a same-store restore rewinds seqs) adopts an older read", () => {
    const sets = new StatusSets();
    sets.applySet("task", set([a, b]), cursor(boardA, 10));
    sets.applyEvent(event(boardA, 11, "status_deleted", { kind: "task", status_id: b, moved: 0 }));
    sets.applyEvent(event(boardA, 12, "status_updated", { status: { ...status(a, 0), name: "Doing" } }));
    sets.reset();
    expect(sets.loaded("task")).toBe(false);
    // The restored board, read at seq 5: b is back and a has its old name.
    sets.applySet("task", set([a, b]), cursor(boardA, 5));
    expect(sets.list("task").map((s) => [s.id, s.name])).toEqual([[a, a], [b, b]]);
  });
});

describe("AliasList (board settings: former slugs by seq, a read and events in either order, timelines)", () => {
  const released = (store: string, seq: number, slug: string): EventEnvelope => event(store, seq, "board_updated", { fields: ["aliases"], changes: [], released_alias: slug });

  it("the first read always applies, with releases newer than its cursor on top; older reads change nothing", () => {
    const list = new AliasList();
    // A release arrives before the first read answers: nothing to show yet, and the read is not lost.
    expect(list.applyEvent(released(boardA, 12, "web"))).toBe("released");
    expect(list.aliases).toBeNull();
    list.applyRead(["site", "web"], cursor(boardA, 10));
    expect(list.aliases).toEqual(["site", "web"].filter((slug) => slug !== "web"));
    // An older read never brings a released slug back, nor replaces a newer read.
    list.applyRead(["old", "site", "web"], cursor(boardA, 9));
    expect(list.aliases).toEqual(["site"]);
    // A replayed release (the same slug, the same seq) changes nothing; a newer read is taken as it is (a later rename may add the slug back).
    list.applyEvent(released(boardA, 12, "web"));
    expect(list.aliases).toEqual(["site"]);
    list.applyRead(["site", "web"], cursor(boardA, 20));
    expect(list.aliases).toEqual(["site", "web"]);
    // A rename adds a former slug: the caller reads the board again.
    expect(list.applyEvent(event(boardA, 21, "board_updated", { fields: ["slug"] }))).toBe("reread");
  });

  it("releases are guarded per slug: our own answer never hides another admin's older release", () => {
    const list = new AliasList();
    list.applyRead(["x", "y", "z"], cursor(boardA, 90));
    // Another admin releases x (seq 100); we release y (seq 101), and our answer arrives before x's event.
    list.applyReleased("y", 101);
    expect(list.aliases).toEqual(["x", "z"]);
    expect(list.applyEvent(released(boardA, 100, "x"))).toBe("released");
    expect(list.aliases).toEqual(["z"]);
    // Our release's own event (seq 101) is a replay for y; a read older than both brings neither back.
    list.applyEvent(released(boardA, 101, "y"));
    list.applyRead(["x", "y", "z"], cursor(boardA, 95));
    expect(list.aliases).toEqual(["z"]);
  });

  it("a new timeline (a restore: another store id, or a reset in the same store) forgets the seqs and takes the next read", () => {
    const list = new AliasList();
    list.applyRead(["a"], cursor(boardA, 50));
    list.applyEvent(released(boardA, 51, "a"));
    expect(list.aliases).toEqual([]);
    // Restored into another store: its seqs start lower, and its read is taken.
    list.applyRead(["a", "b"], cursor(boardB, 5));
    expect(list.aliases).toEqual(["a", "b"]);
    // An event of the old store is not this timeline's.
    list.applyEvent(released(boardA, 60, "b"));
    expect(list.aliases).toEqual(["a", "b"]);
    // A reset in the same store (a backup restore that rewinds seqs): the next read is taken whatever its seq.
    list.reset();
    list.applyRead(["c"], cursor(boardB, 3));
    expect(list.aliases).toEqual(["c"]);
  });
});

describe("MembersList role changes (board settings: the newer of an answer and an event wins)", () => {
  const alice = { id: "agt_alice", name: "alice" };
  const member = (role: "admin" | "member"): { agent: typeof alice; joined_at: number; role: typeof role } => ({ agent: alice, joined_at: 1, role });
  const roleEvent = (seq: number, role: string): EventEnvelope => event(boardA, seq, "member_role_changed", { board_id: boardId, agent: alice, role, previous_role: "member" });
  const roleOf = (list: MembersList): string | undefined => list.rows[0]?.role;

  it("applies an answer and an event in seq order, whichever arrives first", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const loaded = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5) });
    await loaded;
    // Our promotion answers at seq 7; another admin's older demotion event (seq 6) arrives after it.
    list.applyRole(alice.id, "admin", cursor(boardA, 7));
    list.applyEvent(roleEvent(6, "member"));
    expect(roleOf(list)).toBe("admin");
    // A newer event (seq 9) wins; then an older answer (seq 8) changes nothing.
    list.applyEvent(roleEvent(9, "member"));
    list.applyRole(alice.id, "admin", cursor(boardA, 8));
    expect(roleOf(list)).toBe("member");
    // A role change patches the row: nothing is re-read.
    expect(fake.calls.filter((call) => call.method === "list_members")).toHaveLength(0);
  });

  it("a page read before a role change does not undo it, and an event older than a page does not override the page", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const first = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5) });
    await first;
    // A join re-reads the list; the role changes (answer at seq 10) while that read is in flight.
    list.applyEvent(event(boardA, 8, "member_joined", { board_id: boardId, agent: { id: "agt_bob", name: "bob" } }));
    list.applyRole(alice.id, "admin", cursor(boardA, 10));
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 9) });
    await flush();
    expect(roleOf(list)).toBe("admin");
    // A newer read (seq 12) says member; a late event from seq 11 does not override it.
    const again = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 12) });
    await again;
    list.applyEvent(roleEvent(11, "admin"));
    expect(roleOf(list)).toBe("member");
    // Another store's answer is not comparable: ignored until a read of that store.
    list.applyRole(alice.id, "admin", cursor(boardB, 99));
    expect(roleOf(list)).toBe("member");
  });

  it("keeps a role change that arrives while the first page is in flight, over that page's older role", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const first = list.load();
    // Promoted (seq 6) before the first page, read at seq 5, answers.
    list.applyEvent(roleEvent(6, "admin"));
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5) });
    await first;
    expect(roleOf(list)).toBe("admin");
    // A newer page (seq 7) that says member wins over it.
    const again = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 7) });
    await again;
    expect(roleOf(list)).toBe("member");
  });

  it("adds and removals apply by seq: an older page undoes neither, and the list keeps its rows while it re-reads (board settings)", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const bob = { id: "agt_bob", name: "bob" };
    const names = (): string[] => list.rows.map((row) => row.agent.name).sort();
    const first = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5) });
    await first;
    // A re-read starts; the rows stay shown until its page lands.
    const reread = list.load();
    expect(names()).toEqual(["alice"]);
    // add_member answers (seq 7) and remove_member answers (seq 8) while that page (seq 6) is in flight.
    list.applyMember({ agent: bob, joined_at: 7, role: "admin" }, cursor(boardA, 7));
    list.applyLeft(alice.id, cursor(boardA, 8));
    expect(names()).toEqual(["bob"]);
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 6) });
    await reread;
    expect(names()).toEqual(["bob"]);
    expect(list.rows[0]?.role).toBe("admin");
    // Events patch at once (and re-read); an older event changes nothing.
    list.applyEvent(event(boardA, 7, "member_left", { board_id: boardId, agent: bob }));
    expect(names()).toEqual(["bob"]);
    list.applyEvent(event(boardA, 9, "member_joined", { board_id: boardId, agent: alice, role: "admin", admin: true }));
    expect(names()).toEqual(["alice", "bob"]);
    expect(list.rows.find((row) => row.agent.id === alice.id)?.role).toBe("admin");
    list.applyEvent(event(boardA, 10, "member_left", { board_id: boardId, agent: bob }));
    expect(names()).toEqual(["alice"]);
  });

  it("a page's members are membership known as of its seq: an older removal answer does not drop them", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const first = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5) });
    await first;
    // A reload resets the list; the newer page (seq 10) shows alice.
    const again = list.reset();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 10) });
    await again;
    // A remove_member answer from before it (seq 8) lands late: alice stays.
    list.applyLeft(alice.id, cursor(boardA, 8));
    expect(list.rows.map((row) => row.agent.id)).toEqual([alice.id]);
    // A newer removal (seq 11) applies.
    list.applyLeft(alice.id, cursor(boardA, 11));
    expect(list.rows).toEqual([]);
  });

  it("a reload in the same timeline keeps the removal guards: a delayed older add answer does not restore the member", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const first = list.refresh(0);
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5) });
    await first;
    // alice removed (answer, seq 8); a same-timeline reload's page (seq 9) does not list her.
    list.applyLeft(alice.id, cursor(boardA, 8));
    const reload = list.refresh(0);
    fake.resolve("list_members", { items: [], cursor: cursor(boardA, 9) });
    await reload;
    // An add_member answer from before the removal (seq 7) lands late: she stays removed.
    list.applyMember(member("member"), cursor(boardA, 7));
    expect(list.rows).toEqual([]);
    // A new timeline (a restore) forgets the guards: an older page is adopted.
    const restored = list.refresh(1);
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 3) });
    await restored;
    expect(list.rows.map((row) => row.agent.id)).toEqual([alice.id]);
  });

  it("retries the first page when a refresh's first page failed (its token is gone), else the next page", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const first = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5), next: "p2" });
    await first;
    // A refresh's first page fails: the rows stay, and Retry reads the first page again.
    const refresh = list.load();
    fake.reject("list_members", { code: "unavailable", message: "busy", retryable: true });
    await refresh;
    expect(list.error).toBe(true);
    void list.retry();
    expect((fake.calls.find((call) => call.method === "list_members")?.params as { after?: string }).after).toBeUndefined();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 6), next: "p2" });
    await flush();
    // A failed next page is retried from its token.
    const more = list.loadMore();
    fake.reject("list_members", { code: "unavailable", message: "busy", retryable: true });
    await more;
    void list.retry();
    expect((fake.calls.find((call) => call.method === "list_members")?.params as { after?: string }).after).toBe("p2");
  });

  it("a timeline reset (a same-store restore rewinds seqs) adopts an older page and drops a page from before it", async () => {
    const fake = deferredRpc();
    const list = new MembersList(fake.rpc, boardId);
    const first = list.load();
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 10) });
    await first;
    list.applyEvent(roleEvent(12, "admin"));
    // A page requested before the reset answers after it: not applied.
    const stale = list.load();
    const restored = list.reset();
    fake.resolve("list_members", { items: [member("admin")], cursor: cursor(boardA, 11) });
    await stale;
    // The restored board (seq 5) says member: adopted although its seq is older.
    fake.resolve("list_members", { items: [member("member")], cursor: cursor(boardA, 5) });
    await restored;
    expect(roleOf(list)).toBe("member");
  });
});

// ---- filter-query contract ------------------------------------------------

const f = (p: Partial<CardFilters> = {}): CardFilters => ({ label: "", project: "", pr: null, ...p });

describe("filtersToServerText", () => {
  it("produces an empty string when no filters are active", () => {
    expect(filtersToServerText(f(), "")).toBe("");
  });

  it("translates a label filter", () => {
    expect(filtersToServerText(f({ label: "lbl_123" }), "")).toBe("label:lbl_123");
  });

  it("translates project:none and a project id", () => {
    expect(filtersToServerText(f({ project: "none" }), "")).toBe("project:none");
    expect(filtersToServerText(f({ project: "prj_abc" }), "")).toBe("project:prj_abc");
  });

  it("translates a PR reference filter", () => {
    const pr = { kind: "pr" as const, ref: { owner: "org", repo: "app", number: 42, canonical: "org/app#42" } };
    expect(filtersToServerText(f({ pr }), "")).toBe("pr:org/app#42");
  });

  it("translates a repo filter", () => {
    const pr = { kind: "repo" as const, repo: { owner: "org", repo: "app", canonical: "org/app" } };
    expect(filtersToServerText(f({ pr }), "")).toBe("repo:org/app");
  });

  it("translates status category", () => {
    expect(filtersToServerText(f({ category: "active" }), "")).toBe("status-category:active");
  });

  it("translates stale durations", () => {
    expect(filtersToServerText(f({ staleMs: 3_600_000 }), "")).toBe("stale:1h");
    expect(filtersToServerText(f({ staleMs: 14_400_000 }), "")).toBe("stale:4h");
    expect(filtersToServerText(f({ staleMs: 86_400_000 }), "")).toBe("stale:1d");
  });

  it("appends the q text as bare words (server title search)", () => {
    expect(filtersToServerText(f(), "my task")).toBe("my task");
    expect(filtersToServerText(f({ label: "lbl_1" }), "bug")).toBe("label:lbl_1 bug");
  });

  it("wraps q text with filter grammar characters in a title search", () => {
    expect(filtersToServerText(f(), "foo:bar")).toBe('title:"foo:bar"');
    expect(filtersToServerText(f(), "foo(bar)")).toBe('title:"foo(bar)"');
    expect(filtersToServerText(f(), "-foo")).toBe('title:"-foo"');
    expect(filtersToServerText(f(), "foo OR bar")).toBe('title:"foo OR bar"');
    expect(filtersToServerText(f(), "OR")).toBe('title:"OR"');
    expect(filtersToServerText(f(), 'foo"bar')).toBe('title:"foo\\"bar"');
    expect(filtersToServerText(f(), "priority>=high")).toBe('title:"priority>=high"');
    expect(filtersToServerText(f(), "updated<7d")).toBe('title:"updated<7d"');
  });

  it("omits staleMs: 0", () => {
    expect(filtersToServerText(f({ staleMs: 0 }), "")).toBe("");
  });
});

describe("BoardFilterController", () => {
  const makeEnv = (boardIdGetter: () => string = () => boardId) => {
    const fake = deferredRpc();
    const seeded: ItemCard[] = [];
    let notifications = 0;
    const ctrl = new BoardFilterController(
      fake.rpc,
      boardIdGetter,
      "task",
      (cards, _cursor) => seeded.push(...cards),
      () => notifications++,
    );
    return { fake, ctrl, seeded, notifications: () => notifications };
  };

  it("queries grouped by status and seeds cards on setFilter", async () => {
    const { fake, ctrl, seeded, notifications } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    // Both parse_filter and query_items start in parallel.
    expect(fake.calls).toHaveLength(2);
    expect(fake.calls.find((c) => c.method === "parse_filter")?.params).toEqual({
      text: "label:lbl_1",
      boards: [boardId],
    });

    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: { all: [] }, resolved: { all: [] }, classes: ["label"] });
    const c1 = card("tsk_f1", todo, "a0");
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 1, items: [c1] }],
      cursor: cursor(boardA, 1),
    });

    await setting;

    expect(ctrl.active).toBe(true);
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);
    expect(ctrl.hasMore(todo)).toBe(false);
    expect(ctrl.total(todo)).toBe(1);
    expect(seeded).toContainEqual(c1);
    expect(notifications()).toBeGreaterThan(0);

    ctrl.dispose();
  });

  it("clears results and notifies when filter is removed", async () => {
    const { fake, ctrl, notifications } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;

    const before = notifications();
    await ctrl.setFilter(f(), "");

    expect(ctrl.active).toBe(false);
    expect(ctrl.idsFor(todo)).toEqual([]);
    expect(notifications()).toBeGreaterThan(before);

    ctrl.dispose();
  });

  it("re-queries on matching SSE events", async () => {
    const { fake, ctrl } = makeEnv();

    // Load a label filter (server-only: label changes drive re-queries).
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;

    // A label_updated event should trigger a re-query.
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "agt_test", actor_name: "test", board: boardId, kind: "label_updated", data: {} });
    expect(fake.calls.some((c) => c.method === "query_items")).toBe(true);

    ctrl.dispose();
  });

  it("ignores events from other boards", async () => {
    const { fake, ctrl } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;

    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "agt_test", actor_name: "test", board: "brd_other", kind: "label_updated", data: {} });
    expect(fake.calls.every((c) => c.method !== "query_items")).toBe(true);

    ctrl.dispose();
  });

  it("honours epoch: a stale query result does not overwrite a newer filter", async () => {
    const { fake, ctrl, seeded } = makeEnv();

    // Start filter A, then immediately change to filter B before A resolves.
    void ctrl.setFilter(f({ label: "lbl_1" }), "");
    const setB = ctrl.setFilter(f({ label: "lbl_2" }), "");

    // Filter A's requests resolve first (stale epoch).
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, classes: [] }, 0);
    const staleCard = card("tsk_stale", todo, "a0");
    fake.resolve("query_items", { items: [staleCard], groups: [{ key: todo, total: 1, items: [staleCard] }], cursor: cursor(boardA, 1) }, 0);

    // Filter B's requests resolve with fresh results.
    fake.resolve("parse_filter", { canonical: "label:lbl_2", filter: {}, classes: [] }, 0);
    const freshCard = card("tsk_fresh", todo, "b0");
    fake.resolve("query_items", { items: [freshCard], groups: [{ key: todo, total: 1, items: [freshCard] }], cursor: cursor(boardA, 2) }, 0);

    await setB;

    // Only B's card should be in the filter results.
    expect(ctrl.idsFor(todo)).toEqual([freshCard.id]);

    ctrl.dispose();
    void seeded;
  });

  it("matches SSE events against the resolved boardId, not the initial slug", async () => {
    // The getter starts returning the slug; after the snapshot loads it
    // returns the real board id.  applyEvent must use the getter's current
    // value so events are not dropped during the slug-to-id transition.
    let resolvedId = "my-board";
    const { fake, ctrl } = makeEnv(() => resolvedId);

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;

    // Event arrives on the slug before the id resolves: should match.
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "agt_test", actor_name: "test", board: "my-board", kind: "label_updated", data: {} });
    expect(fake.calls.some((c) => c.method === "query_items")).toBe(true);

    // Resolve the id; event on the old slug should now miss.
    resolvedId = boardId;
    // Reset the calls list by consuming pending queries.
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 2) });
    await flush();
    ctrl.applyEvent({ cursor: cursor(boardA, 3), seq: 3, at: 3, actor: "agt_test", actor_name: "test", board: "my-board", kind: "label_updated", data: {} });
    expect(fake.calls.every((c) => c.method !== "query_items")).toBe(true);

    // Event on the real id now matches.
    ctrl.applyEvent({ cursor: cursor(boardA, 4), seq: 4, at: 4, actor: "agt_test", actor_name: "test", board: boardId, kind: "label_updated", data: {} });
    expect(fake.calls.some((c) => c.method === "query_items")).toBe(true);

    ctrl.dispose();
  });

  it("coalesces concurrent SSE events: fires one follow-up query when the in-flight query settles", async () => {
    const { fake, ctrl } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    // Both parse_filter and query_items are in flight; hold query_items.
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    // Fire three SSE events while query_items is still in flight.
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "label_updated", data: {} });
    ctrl.applyEvent({ cursor: cursor(boardA, 3), seq: 3, at: 3, actor: "a", actor_name: "a", board: boardId, kind: "label_updated", data: {} });
    ctrl.applyEvent({ cursor: cursor(boardA, 4), seq: 4, at: 4, actor: "a", actor_name: "a", board: boardId, kind: "label_updated", data: {} });
    // No extra queries yet — coalesced into pendingRequery.
    expect(fake.calls.filter((c) => c.method === "query_items")).toHaveLength(1);

    // Settle the initial query_items.
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;
    await flush();

    // Exactly one follow-up query was fired (not three).
    expect(fake.calls.filter((c) => c.method === "query_items")).toHaveLength(1);

    ctrl.dispose();
  });

  it("skips parse_filter on SSE re-query", async () => {
    const { fake, ctrl } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;

    // SSE re-query: no parse_filter call, only query_items.
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "label_updated", data: {} });
    expect(fake.calls.every((c) => c.method !== "parse_filter")).toBe(true);
    expect(fake.calls.some((c) => c.method === "query_items")).toBe(true);
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 2) });
    await flush();

    ctrl.dispose();
  });

  it("sends order:rank to query_items", async () => {
    const { fake, ctrl } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    expect(fake.calls.some((c) =>
      c.method === "query_items" && (c.params as { order?: string }).order === "rank",
    )).toBe(true);

    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;

    ctrl.dispose();
  });

  it("preserves groups and sets local error on background re-query failure", async () => {
    const { fake, ctrl } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    // Seed a group before the error so we can verify it is kept.
    const c1 = card("tsk_e1", todo, "a0");
    fake.resolve("query_items", { items: [c1], groups: [{ key: todo, total: 1, items: [c1] }], cursor: cursor(boardA, 1) });
    await setting;
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);

    // Reject a background re-query triggered by an SSE event.
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "label_updated", data: {} });
    fake.reject("query_items", { code: "internal", message: "oops" });
    await flush();

    // Groups must be preserved (stale but visible) and the error tracked locally.
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);
    expect(ctrl.error).not.toBeNull();

    ctrl.dispose();
  });

  it("passes the query page cursor to the seedCards callback", async () => {
    const fake = deferredRpc();
    const cursors: Cursor[] = [];
    const ctrl = new BoardFilterController(
      fake.rpc,
      () => boardId,
      "task",
      (_cards, cur) => cursors.push(cur),
      () => {},
    );

    const pageCursor = cursor(boardA, 7);
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", {
      items: [card("tsk_c1", todo, "a0")],
      groups: [{ key: todo, total: 1, items: [card("tsk_c1", todo, "a0")] }],
      cursor: pageCursor,
    });
    await setting;

    expect(cursors).toContain(pageCursor);
    ctrl.dispose();
  });

  it("removes a deleted item from groups at once without re-querying", async () => {
    const { fake, ctrl } = makeEnv();

    const c1 = card("tsk_d1", todo, "a0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", { items: [c1], groups: [{ key: todo, total: 1, items: [c1] }], cursor: cursor(boardA, 1) });
    await setting;
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);

    const callsBefore = fake.calls.length;
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "item_deleted", item: c1.id, data: {} });

    expect(ctrl.idsFor(todo)).toEqual([]);
    expect(ctrl.total(todo)).toBe(0);
    // No new RPC call: removal is local.
    expect(fake.calls.length).toBe(callsBefore);

    ctrl.dispose();
  });

  it("removes a deleted item when item_id is in event data (not on envelope)", async () => {
    const { fake, ctrl } = makeEnv();

    const c1 = card("tsk_d2", todo, "a0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", { items: [c1], groups: [{ key: todo, total: 1, items: [c1] }], cursor: cursor(boardA, 1) });
    await setting;

    const callsBefore = fake.calls.length;
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "item_deleted", data: { item_id: c1.id } });

    expect(ctrl.idsFor(todo)).toEqual([]);
    expect(ctrl.total(todo)).toBe(0);
    expect(fake.calls.length).toBe(callsBefore);

    ctrl.dispose();
  });

  it("re-queries on item events when all conditions are card-evaluable", async () => {
    const { fake, ctrl } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 1) });
    await setting;

    // item_updated does not trigger requeryOn for a card-only filter,
    // but CARD_CHANGES includes it so the result stays current.
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "item_updated", data: {} });
    expect(fake.calls.some((c) => c.method === "query_items")).toBe(true);

    ctrl.dispose();
  });

  it("clears groups at once when filter text changes", async () => {
    const { fake, ctrl } = makeEnv();

    // Load filter A.
    const settingA = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    const c1 = card("tsk_ab1", todo, "a0");
    fake.resolve("query_items", { items: [c1], groups: [{ key: todo, total: 1, items: [c1] }], cursor: cursor(boardA, 1) });
    await settingA;
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);

    // Change to filter B; groups clear before B's results arrive.
    void ctrl.setFilter(f({ label: "lbl_2" }), "");
    expect(ctrl.idsFor(todo)).toEqual([]);

    // Settle B's queries.
    fake.resolve("parse_filter", { canonical: "label:lbl_2", filter: {}, resolved: { all: [] }, classes: [] }, 0);
    fake.resolve("query_items", { items: [], groups: [], cursor: cursor(boardA, 2) }, 0);
    await flush();

    ctrl.dispose();
  });

  it("loadMoreFiltered appends items to the status group", async () => {
    const { fake, ctrl, seeded } = makeEnv();

    const c1 = card("tsk_p1", todo, "a0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 2, items: [c1], next: "tok_next" }],
      cursor: cursor(boardA, 1),
    });
    await setting;
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);
    expect(ctrl.hasMore(todo)).toBe(true);

    // Page the next slice: query_items with `group` returns a flat page.
    const c2 = card("tsk_p2", todo, "b0");
    const paging = ctrl.loadMoreFiltered(todo);
    fake.resolve("query_items", {
      items: [c2],
      next: undefined,
      cursor: cursor(boardA, 2),
    });
    await paging;

    expect(ctrl.idsFor(todo)).toEqual([c1.id, c2.id]);
    expect(ctrl.hasMore(todo)).toBe(false);
    expect(seeded).toContainEqual(c2);

    ctrl.dispose();
  });

  it("still re-queries on item events when parse_filter fails", async () => {
    const { fake, ctrl } = makeEnv();

    const c1 = card("tsk_pf1", todo, "a0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.reject("parse_filter", { code: "invalid_request", message: "parse failed" });
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 1, items: [c1] }],
      cursor: cursor(boardA, 1),
    });
    await setting;
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);

    const before = fake.calls.filter((c) => c.method === "query_items").length;
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "item_updated", data: {} });
    expect(fake.calls.filter((c) => c.method === "query_items").length).toBe(before + 1);

    ctrl.dispose();
  });

  it("ignores abort rejections when disposed while a query is in flight", async () => {
    const fake = deferredRpc();
    const notices: string[] = [];
    const ctrl = new BoardFilterController(
      fake.rpc,
      () => boardId,
      "task",
      () => {},
      () => {},
      (msg) => notices.push(msg),
    );

    const pending = ctrl.setFilter(f({ label: "lbl_1" }), "");
    ctrl.dispose();
    fake.reject("parse_filter", new DOMException("aborted", "AbortError"));
    fake.reject("query_items", new DOMException("aborted", "AbortError"));
    await pending;

    expect(ctrl.error).toBeNull();
    expect(notices).toEqual([]);
  });

  it("seedHeldCards preserves placement when a later unfiltered column page loads the same version", () => {
    const store = new BoardStore();
    const first = card("tsk_pg1", todo, "a0", 1);
    const second = card("tsk_pg2", todo, "b0", 1);
    const statusObj = { id: todo, board_id: boardId, kind: "task", name: "Todo", category: "queued", position: 1 } as any;
    store.applySnapshot({
      board: { id: boardId, slug: "demo", name: "Demo", created_at: 1, updated_at: 1 } as any,
      labels: [],
      members: [],
      projects: [],
      columns: [{ status: statusObj, items: [first], next: "tok_2", total: 2 }],
      cursor: cursor(boardA, 1),
    } as any);
    // Seed a card from a filtered query beyond page 1.
    store.seedHeldCards([second], cursor(boardA, 2));
    // Later, the unfiltered column pages in `second` at the same version.
    const req = store.beginPage(todo, 1)!;
    store.applyPage(todo, req.generation, { items: [second], next: undefined, cursor: cursor(boardA, 3) });
    expect(store.columnIds(todo)).toEqual([first.id, second.id]);
  });

  it("total(status) reflects the server group total", async () => {
    const { fake, ctrl } = makeEnv();

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", {
      canonical: "label:lbl_1",
      filter: { all: [] },
      resolved: { all: [{ field: "label", op: "any_of", values: { type: "labels", values: [["lbl_1"]] }, class: "card" }] },
      classes: ["label"],
    });
    const c1 = card("tsk_t1", todo, "a0");
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 42, items: [c1] }],
      cursor: cursor(boardA, 1),
    });
    await setting;

    expect(ctrl.total(todo)).toBe(42);
    expect(ctrl.total(doing)).toBeUndefined();

    ctrl.dispose();
  });

  it("re-queries after item_deleted arrives while a query is in flight", async () => {
    const { fake, ctrl } = makeEnv();
    const c1 = card("tsk_inflight", todo, "a0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    // Delete arrives while query_items is pending.
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "item_deleted", item: c1.id, data: {} });
    // First response completes with c1, then pendingRequery fires a second query_items (1 pending in fake.calls).
    fake.resolve("query_items", { items: [c1], groups: [{ key: todo, total: 1, items: [c1] }], cursor: cursor(boardA, 1) });
    await setting;
    expect(fake.calls.filter((c) => c.method === "query_items").length).toBe(1);
    fake.resolve("query_items", { items: [], groups: [{ key: todo, total: 0, items: [] }], cursor: cursor(boardA, 2) });
    await new Promise((r) => setTimeout(r, 0));
    expect(ctrl.idsFor(todo)).toEqual([]);
    expect(ctrl.total(todo)).toBe(0);
    ctrl.dispose();
  });

  it("re-pages from the server on SSE refresh when membership changes and discards older pages", async () => {
    const { fake, ctrl } = makeEnv();
    const c1 = card("tsk_p1", todo, "a0");
    const c2 = card("tsk_p2", todo, "b0");
    const c3 = card("tsk_p3", todo, "c0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 3, items: [c1], next: "tok_p2" }],
      cursor: cursor(boardA, 1),
    });
    await setting;

    // Load page 2 (now 2 items loaded: c1, c2).
    const paging = ctrl.loadMoreFiltered(todo);
    fake.resolve("query_items", { items: [c2], next: "tok_p3", cursor: cursor(boardA, 2) });
    await paging;
    expect(ctrl.idsFor(todo)).toEqual([c1.id, c2.id]);
    expect(ctrl.hasMore(todo)).toBe(true);

    // Start an older page-3 request, then fire an SSE refresh where c2 lost the label
    // and c3 shifted into page 2 (total now 2: [c1, c3], terminal).
    const stalePage = ctrl.loadMoreFiltered(todo);
    ctrl.applyEvent({ cursor: cursor(boardA, 3), seq: 3, at: 3, actor: "a", actor_name: "a", board: boardId, kind: "item_updated", data: {} });
    // fake.calls has [stalePage (index 0), refreshPage1 (index 1)].
    // Resolve refreshPage1 first: returns fresh page 1 [c1], total 2, fresh next "tok_fresh_p2".
    fake.resolve(
      "query_items",
      { items: [c1], groups: [{ key: todo, total: 2, items: [c1], next: "tok_fresh_p2" }], cursor: cursor(boardA, 4) },
      1,
    );
    await new Promise((r) => setTimeout(r, 0));
    // Refresh automatically re-pages from "tok_fresh_p2" to preserve loaded depth (2).
    // Resolve the refresh re-page (index 1) with c3 and terminal next.
    fake.resolve("query_items", { items: [c3], next: undefined, cursor: cursor(boardA, 4) }, 1);
    await new Promise((r) => setTimeout(r, 0));

    // Membership updated cleanly: c2 is gone, c3 is present, total=2, hasMore=false.
    expect(ctrl.idsFor(todo)).toEqual([c1.id, c3.id]);
    expect(ctrl.total(todo)).toBe(2);
    expect(ctrl.hasMore(todo)).toBe(false);

    // Now the older stalePage resolves with obsolete c2 and stale token "tok_old_p4";
    // refreshGen discards it so it cannot overwrite the newer refresh state.
    fake.resolve("query_items", { items: [c2], next: "tok_old_p4", cursor: cursor(boardA, 2) }, 0);
    await stalePage;
    expect(ctrl.idsFor(todo)).toEqual([c1.id, c3.id]);
    expect(ctrl.hasMore(todo)).toBe(false);
    ctrl.dispose();
  });

  it("re-queries when item_deleted hits an unloaded card and never resurrects deleted IDs from pending pages", async () => {
    const { fake, ctrl } = makeEnv();
    const c1 = card("tsk_d10", todo, "a0");
    const c2 = card("tsk_d20", todo, "b0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 2, items: [c1], next: "tok_p2" }],
      cursor: cursor(boardA, 1),
    });
    await setting;

    // Start loading page 2, then delete c2 before page 2 resolves.
    const paging = ctrl.loadMoreFiltered(todo);
    ctrl.applyEvent({ cursor: cursor(boardA, 2), seq: 2, at: 2, actor: "a", actor_name: "a", board: boardId, kind: "item_deleted", item: c2.id, data: {} });
    // Deleting while paging / outside loaded IDs starts a corrective refresh (index 1).
    expect(fake.calls.filter((c) => c.method === "query_items").length).toBe(2);
    // Even if page 2 resolves first with c2, deletedIds filters c2 out and lowers total.
    fake.resolve("query_items", { items: [c2], next: undefined, cursor: cursor(boardA, 1) }, 0);
    await paging;
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);
    expect(ctrl.total(todo)).toBe(1);
    // Even if the corrective refresh fails, c2 stays gone.
    fake.reject("query_items", new Error("refresh failed"), 0);
    await new Promise((r) => setTimeout(r, 0));
    expect(ctrl.idsFor(todo)).toEqual([c1.id]);
    expect(ctrl.total(todo)).toBe(1);
    ctrl.dispose();
  });

  it("exposes filtered paging error and retries on force=true", async () => {
    const { fake, ctrl } = makeEnv();
    const c1 = card("tsk_e1", todo, "a0");
    const c2 = card("tsk_e2", todo, "b0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 2, items: [c1], next: "tok_e2" }],
      cursor: cursor(boardA, 1),
    });
    await setting;

    const failPage = ctrl.loadMoreFiltered(todo);
    fake.reject("query_items", new Error("network down"));
    await failPage;
    expect(ctrl.groupError(todo)).toBe("Could not filter tasks.");

    // Non-forced call does not re-send while errored.
    const callsBefore = fake.calls.length;
    await ctrl.loadMoreFiltered(todo);
    expect(fake.calls.length).toBe(callsBefore);

    // Forced retry clears error and appends page 2.
    const retryPage = ctrl.loadMoreFiltered(todo, true);
    fake.resolve("query_items", { items: [c2], next: undefined, cursor: cursor(boardA, 2) });
    await retryPage;
    expect(ctrl.groupError(todo)).toBeUndefined();
    expect(ctrl.idsFor(todo)).toEqual([c1.id, c2.id]);
    ctrl.dispose();
  });

  it("retries query_busy automatically and reschedules clock tick after failure", async () => {
    vi.useFakeTimers();
    try {
      const { fake, ctrl } = makeEnv();
      const c1 = card("tsk_clk", todo, "a0");
      const setting = ctrl.setFilter(f({ staleMs: 3_600_000 }), "");
      // Simulate parse_filter rejection + initial query_busy retry -> success.
      fake.reject("parse_filter", new Error("parse unavailable"));
      fake.reject("query_items", {
        code: "unavailable",
        message: "busy",
        details: { reason: "query_busy" },
        retryable: true,
      });
      await vi.advanceTimersByTimeAsync(1_000);
      fake.resolve("query_items", {
        items: [c1],
        groups: [{ key: todo, total: 1, items: [c1] }],
        cursor: cursor(boardA, 1),
      });
      await setting;
      expect(ctrl.idsFor(todo)).toEqual([c1.id]);

      // Clock tick fires at 60s even when parse_filter rejected; fail it and confirm another tick schedules.
      expect(fake.calls.filter((c) => c.method === "query_items").length).toBe(0);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(fake.calls.filter((c) => c.method === "query_items").length).toBe(1);
      fake.reject("parse_filter", new Error("down"));
      fake.reject("query_items", new Error("tick failed"));
      await vi.advanceTimersByTimeAsync(0);
      // Failed fallback clock tick preserves existing results instead of clearing groups.
      expect(ctrl.idsFor(todo)).toEqual([c1.id]);
      expect(fake.calls.filter((c) => c.method === "query_items").length).toBe(0);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(fake.calls.filter((c) => c.method === "query_items").length).toBe(1);
      ctrl.dispose();
    } finally {
      vi.useRealTimers();
    }
  });

  it("never resurrects an item deleted while refresh re-paging is awaiting page 2", async () => {
    const { fake, ctrl } = makeEnv();
    const c1 = card("tsk_rdel1", todo, "a0");
    const c2 = card("tsk_rdel2", todo, "b0");
    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 2, items: [c1], next: "tok_p2" }],
      cursor: cursor(boardA, 1),
    });
    await setting;

    // Load page 2 so target depth is 2.
    const load2 = ctrl.loadMoreFiltered(todo);
    fake.resolve("query_items", { items: [c2], next: undefined, cursor: cursor(boardA, 2) });
    await load2;
    expect(ctrl.idsFor(todo)).toEqual([c1.id, c2.id]);

    // Trigger refresh (page 1 resolves with c1 + next token, starting re-page for page 2).
    ctrl.applyEvent({ cursor: cursor(boardA, 3), seq: 3, at: 3, actor: "a", actor_name: "a", board: boardId, kind: "item_updated", data: {} });
    fake.resolve("query_items", {
      items: [c1],
      groups: [{ key: todo, total: 2, items: [c1], next: "tok_r2" }],
      cursor: cursor(boardA, 3),
    });
    await new Promise((r) => setTimeout(r, 0));

    // Delete c1 while refresh re-paging awaits page 2.
    ctrl.applyEvent({ cursor: cursor(boardA, 4), seq: 4, at: 4, actor: "a", actor_name: "a", board: boardId, kind: "item_deleted", item: c1.id, data: {} });
    // Resolve refresh page 2 (with c2); commit-time tombstone filter must drop c1.
    fake.resolve("query_items", { items: [c2], next: undefined, cursor: cursor(boardA, 4) });
    await new Promise((r) => setTimeout(r, 0));

    expect(ctrl.idsFor(todo)).toEqual([c2.id]);
    expect(ctrl.total(todo)).toBe(1);
    ctrl.dispose();
  });

  it("seeds each refresh page with its own cursor so page 1 cannot overwrite newer counters", async () => {
    const fake = deferredRpc();
    const store = new BoardStore();
    const c1v1: ItemCard = { ...card("tsk_cur1", todo, "a0"), version: 1, comment_count: 1 };
    const c1v2: ItemCard = { ...card("tsk_cur1", todo, "a0"), version: 1, comment_count: 5 };
    const c2: ItemCard = { ...card("tsk_cur2", todo, "b0"), version: 1, comment_count: 0 };
    store.applySnapshot(snapshot(boardA, 9, [{ status: status(todo, 0), items: [c1v1, c2], total: 2 }]));

    const ctrl = new BoardFilterController(
      fake.rpc,
      () => boardId,
      "task",
      (cards, cur) => store.seedHeldCards(cards, cur),
      () => {},
    );

    const setting = ctrl.setFilter(f({ label: "lbl_1" }), "");
    fake.resolve("parse_filter", { canonical: "label:lbl_1", filter: {}, resolved: { all: [] }, classes: [] });
    fake.resolve("query_items", {
      items: [c1v1],
      groups: [{ key: todo, total: 2, items: [c1v1], next: "tok_p2" }],
      cursor: cursor(boardA, 9),
    });
    await setting;

    const load2 = ctrl.loadMoreFiltered(todo);
    fake.resolve("query_items", { items: [c2], next: undefined, cursor: cursor(boardA, 9) });
    await load2;

    // Refresh page 1 answers at seq 10 with stale comment_count=1.
    ctrl.applyEvent({ cursor: cursor(boardA, 10), seq: 10, at: 10, actor: "a", actor_name: "a", board: boardId, kind: "item_updated", data: {} });
    fake.resolve("query_items", {
      items: [c1v1],
      groups: [{ key: todo, total: 2, items: [c1v1], next: "tok_r2" }],
      cursor: cursor(boardA, 10),
    });
    await new Promise((r) => setTimeout(r, 0));

    // Before page 2 arrives, store advances c1's counters at seq 11 (comment_count=5).
    store.seedHeldCards([c1v2], cursor(boardA, 11));
    expect(store.card(c1v1.id)?.comment_count).toBe(5);

    // Refresh page 2 answers at seq 12; page 1 must still be seeded at seq 10, keeping seq 11's count.
    fake.resolve("query_items", { items: [c2], next: undefined, cursor: cursor(boardA, 12) });
    await new Promise((r) => setTimeout(r, 0));

    expect(store.card(c1v1.id)?.comment_count).toBe(5);
    ctrl.dispose();
  });
});

describe("BoardStore milestone reconciliation", () => {
  const projectId = "prj_1";
  const m1 = "mst_1";
  const m2 = "mst_2";

  it("updates open cards on milestone rename and delete and ignores stale seqs", () => {
    const store = new BoardStore();
    const t1 = card("tsk_1", todo, "a0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    const t2 = card("tsk_2", todo, "b0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    const t3 = card("tsk_3", todo, "c0", 1, { project_id: projectId, milestone: { id: m2, name: "Beta" } });
    store.applySnapshot(snapshot(boardA, 10, [{ status: status(todo, 0), items: [t1, t2, t3], total: 3 }]));

    store.applyEvent(event(boardA, 9, "project_milestone_renamed", {
      project_id: projectId,
      milestone: { id: m1, project_id: projectId, name: "Stale", position: 0 },
    }));
    expect(store.card(t1.id)?.milestone).toEqual({ id: m1, name: "Alpha" });

    store.applyEvent(event(boardA, 12, "project_milestone_renamed", {
      project_id: projectId,
      milestone: { id: m1, project_id: projectId, name: "Alpha 2", position: 0 },
    }));
    expect(store.card(t1.id)?.milestone).toEqual({ id: m1, name: "Alpha 2" });
    expect(store.card(t2.id)?.milestone).toEqual({ id: m1, name: "Alpha 2" });
    expect(store.card(t3.id)?.milestone).toEqual({ id: m2, name: "Beta" });

    store.seedHeldCards(
      [card(t1.id, todo, "a0", 2, { project_id: projectId, title: "Updated before rename", milestone: { id: m1, name: "Alpha" } })],
      cursor(boardA, 11),
    );
    expect(store.card(t1.id)).toMatchObject({ version: 2, title: "Updated before rename", milestone: { id: m1, name: "Alpha 2" } });

    store.seedHeldCards(
      [card(t1.id, todo, "a0", 2, { project_id: projectId, comment_count: 4, milestone: { id: m1, name: "Alpha 3" } })],
      cursor(boardA, 13),
    );
    expect(store.card(t1.id)).toMatchObject({ comment_count: 4, milestone: { id: m1, name: "Alpha 3" } });

    store.applyEvent(event(boardA, 15, "project_milestone_deleted", {
      project_id: projectId,
      milestone_id: m1,
    }));
    expect(store.card(t1.id)?.milestone).toBeUndefined();
    expect(store.card(t2.id)?.milestone).toBeUndefined();
    expect(store.card(t3.id)?.milestone).toEqual({ id: m2, name: "Beta" });

    store.seedHeldCards(
      [card(t1.id, todo, "a0", 3, { project_id: projectId, title: "Updated before delete", milestone: { id: m1, name: "Alpha 3" } })],
      cursor(boardA, 14),
    );
    expect(store.card(t1.id)).toMatchObject({ version: 3, title: "Updated before delete" });
    expect(store.card(t1.id)?.milestone).toBeUndefined();

    store.applyEvent(event(boardA, 16, "item_updated", {
      item: card(t1.id, todo, "a0", 4, { project_id: projectId, milestone: { id: m2, name: "Beta" } }),
    }));
    expect(store.card(t1.id)?.milestone).toEqual({ id: m2, name: "Beta" });

    store.applyEvent(event(boardA, 17, "item_updated", {
      item: card(t1.id, todo, "a0", 5, { project_id: projectId }),
    }));
    expect(store.card(t1.id)?.milestone).toBeUndefined();

    store.applyEvent(event(boardA, 18, "project_milestone_created", {
      project_id: projectId,
      milestone: { id: "mst_3", project_id: projectId, name: "Gamma", position: 1 },
    }));
    store.applyEvent(event(boardA, 19, "project_milestones_reordered", {
      project_id: projectId,
      order: ["mst_3", m2],
    }));
    expect(store.card(t3.id)?.milestone).toEqual({ id: m2, name: "Beta" });
  });

  it("clears milestone seq state on a reset snapshot", () => {
    const store = new BoardStore();
    const t1 = card("tsk_1", todo, "a0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    store.applySnapshot(snapshot(boardA, 10, [{ status: status(todo, 0), items: [t1], total: 1 }]));
    store.applyEvent(event(boardA, 12, "project_milestone_deleted", { project_id: projectId, milestone_id: m1 }));
    expect(store.card(t1.id)?.milestone).toBeUndefined();

    store.applySnapshot(snapshot(boardA, 5, [{ status: status(todo, 0), items: [t1], total: 1 }]), true);
    expect(store.card(t1.id)?.milestone).toEqual({ id: m1, name: "Alpha" });
  });

  it("propagates a newer milestone name from a page read to off-page held cards", () => {
    const store = new BoardStore();
    const t1 = card("tsk_1", todo, "a0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    const t2 = card("tsk_2", todo, "b0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    store.applySnapshot(snapshot(boardA, 10, [{ status: status(todo, 0), items: [t1, t2], total: 2 }]));

    store.seedHeldCards(
      [card(t1.id, todo, "a0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha 2" } })],
      cursor(boardA, 15),
    );
    expect(store.card(t1.id)?.milestone).toEqual({ id: m1, name: "Alpha 2" });
    expect(store.card(t2.id)?.milestone).toEqual({ id: m1, name: "Alpha 2" });

    store.applyEvent(event(boardA, 12, "project_milestone_renamed", {
      project_id: projectId,
      milestone: { id: m1, project_id: projectId, name: "Alpha 2", position: 0 },
    }));
    expect(store.card(t2.id)?.milestone).toEqual({ id: m1, name: "Alpha 2" });

    store.seedHeldCards(
      [card(t1.id, todo, "a0", 2, { project_id: projectId, milestone: { id: m1, name: "Alpha 3" } })],
      cursor(boardA, 20),
    );
    expect(store.card(t1.id)?.milestone).toEqual({ id: m1, name: "Alpha 3" });
    expect(store.card(t2.id)?.milestone).toEqual({ id: m1, name: "Alpha 3" });
  });

  it("advances milestone seq without scanning held cards when the name is unchanged", () => {
    const store = new BoardStore();
    const t1 = card("tsk_1", todo, "a0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    const t2 = card("tsk_2", todo, "b0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    store.applySnapshot(snapshot(boardA, 10, [{ status: status(todo, 0), items: [t1, t2], total: 2 }]));

    const scan = vi.spyOn(store as unknown as { applyMilestoneUpdate: (id: string, name: string | null) => void }, "applyMilestoneUpdate");
    store.applyEvent(event(boardA, 12, "item_updated", {
      item: card(t1.id, todo, "a0", 2, { project_id: projectId, title: "Edited", milestone: { id: m1, name: "Alpha" } }),
    }));
    expect(scan).not.toHaveBeenCalled();

    store.seedHeldCards(
      [card(t1.id, todo, "a0", 3, { project_id: projectId, title: "Delayed", milestone: { id: m1, name: "Stale" } })],
      cursor(boardA, 11),
    );
    expect(store.card(t1.id)).toMatchObject({ version: 3, title: "Delayed", milestone: { id: m1, name: "Alpha" } });
    expect(scan).not.toHaveBeenCalled();
  });

  it("records a first-seen milestone without scanning held cards, and scans when a known name changes", () => {
    const store = new BoardStore();
    const t1 = card("tsk_1", todo, "a0", 1, { project_id: projectId, milestone: { id: m1, name: "Alpha" } });
    const t2 = card("tsk_2", todo, "b0", 1, { project_id: projectId });
    store.applySnapshot(snapshot(boardA, 10, [{ status: status(todo, 0), items: [t1, t2], total: 2 }]));

    const scan = vi.spyOn(store as unknown as { applyMilestoneUpdate: (id: string, name: string | null) => void }, "applyMilestoneUpdate");
    store.applyEvent(event(boardA, 12, "item_updated", {
      item: card(t2.id, todo, "b0", 2, { project_id: projectId, milestone: { id: m2, name: "Beta" } }),
    }));
    expect(store.card(t2.id)?.milestone).toEqual({ id: m2, name: "Beta" });
    expect(scan).not.toHaveBeenCalled();

    store.seedHeldCards(
      [card(t2.id, todo, "b0", 2, { project_id: projectId, milestone: { id: m2, name: "Beta 2" } })],
      cursor(boardA, 14),
    );
    expect(scan).toHaveBeenCalledTimes(1);
    expect(store.card(t2.id)?.milestone).toEqual({ id: m2, name: "Beta 2" });
  });
});
