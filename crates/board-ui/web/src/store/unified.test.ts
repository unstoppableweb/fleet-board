import { describe, expect, it } from "vitest";
import type { Board, BoardSummary, BoardView, Cursor, EventEnvelope, ItemCard, ItemId, MethodName, ParamsOf, Priority, Rpc, Status, StatusCategory, StatusId } from "../api/types";
import { BoardController } from "./controller";
import { applyServerPage, categoryOf, newServerColumn, resetServerColumn, serverHasMore, statusNote, targetStatus, unifiedColumn, type ServerColumn, type UnifiedBoard } from "./unified";

// Two boards, each with its own controller and store, merged as the unified view does.

it("invalidates the page generation while retaining the displayed range", () => {
  const column = newServerColumn();
  column.through = undefined;
  column.loading = true;
  const generation = column.generation;
  resetServerColumn(column);
  expect(column.generation).toBe(generation + 1);
  expect(column.through).toBeUndefined();
  expect(column.loading).toBe(false);
  expect(serverHasMore(column)).toBe(true);
});

function board(id: string, slug: string): Board {
  return {
    id,
    slug,
    name: slug.toUpperCase(),
    instructions: "",
    instructions_version: 1,
    version: 1,
    created_by: { id: "agt_test", name: "test" },
    created_at: 1,
    updated_at: 1,
  };
}

function status(boardId: string, id: string, name: string, category: StatusCategory, position: number, role?: "duplicate"): Status {
  return { id: id as StatusId, board_id: boardId, kind: "task", name, category, position, ...(role ? { role } : {}) };
}

function card(boardId: string, id: string, statusId: string, rank: string, priority: Priority = "none", version = 1): ItemCard {
  return {
    id: id as ItemId,
    board_id: boardId,
    kind: "task",
    number: Number(id.replace(/\D/g, "")) || 1,
    title: id,
    status_id: statusId as StatusId,
    rank,
    subscriber_count: 0,
    priority,
    version,
    comment_count: 0,
    child_count: 0,
    created_at: 1,
    updated_at: 1,
    status_changed_at: 1,
    created_by: { id: "agt_test", name: "test" },
  };
}

const cursor = (seq: number): Cursor => `dbs_a.${seq}.test`;

function view(b: Board, columns: Array<{ status: Status; items: ItemCard[] }>): BoardView {
  return { board: b, cursor: cursor(1), columns: columns.map((c) => ({ status: c.status, items: c.items, total: c.items.length })) };
}

/** A controller loaded from `snapshot` through a fake RPC that answers only `get_board_view`. */
async function loaded(slug: string, snapshot: BoardView): Promise<BoardController> {
  const rpc: Rpc = <M extends MethodName>(method: M, _params: ParamsOf<M>) =>
    (method === "get_board_view" ? Promise.resolve(snapshot) : new Promise(() => undefined)) as ReturnType<Rpc>;
  const controller = new BoardController(rpc, slug);
  await controller.load();
  return controller;
}

function event(seq: number, onBoard: string, kind: string, data: unknown): EventEnvelope {
  return { cursor: cursor(seq), seq, at: seq, actor: "agt_test", actor_name: "test", board: onBoard, kind, data };
}

describe("the unified view's model", () => {
  it("merges boards into category columns in priority, board and rank order, and follows one board's events", async () => {
    const a = board("brd_a", "alpha");
    const b = board("brd_b", "beta");
    // Board A has two queued statuses ("Queued" and "Ready"); board B has no review status.
    const aQueued = status(a.id, "sts_aq", "Queued", "queued", 1);
    const aReady = status(a.id, "sts_ar", "Ready", "queued", 2);
    const aReview = status(a.id, "sts_av", "In Review", "review", 3);
    const aDup = status(a.id, "sts_ad", "Duplicate", "done", 4, "duplicate");
    const aDone = status(a.id, "sts_ax", "Shipped", "done", 5);
    const bQueued = status(b.id, "sts_bq", "Todo", "queued", 1);
    const bDone = status(b.id, "sts_bx", "Done", "done", 2);
    const a1 = card(a.id, "tsk_1", aQueued.id, "a1");
    const a2 = card(a.id, "tsk_2", aReady.id, "a0", "high");
    const a3 = card(a.id, "tsk_3", aQueued.id, "a0");
    const b4 = card(b.id, "tsk_4", bQueued.id, "a0");
    const b5 = card(b.id, "tsk_5", bQueued.id, "a1", "urgent");
    const controllerA = await loaded("alpha", view(a, [
      { status: aQueued, items: [a3, a1] },
      { status: aReady, items: [a2] },
      { status: aReview, items: [] },
      { status: aDup, items: [] },
      { status: aDone, items: [] },
    ]));
    const controllerB = await loaded("beta", view(b, [
      { status: bQueued, items: [b4, b5] },
      { status: bDone, items: [] },
    ]));
    const boards: UnifiedBoard[] = [
      { id: a.id, slug: a.slug, name: a.name, order: 0, store: controllerA.store },
      { id: b.id, slug: b.slug, name: b.name, order: 1, store: controllerB.store },
    ];
    const ids = (category: StatusCategory, only?: string): string[] =>
      unifiedColumn(boards, category, (entry) => only === undefined || entry.id === only).map((entry) => entry.id);

    // Priority first (urgent, high), then board order, then status position and rank.
    expect(ids("queued")).toEqual(["tsk_5", "tsk_2", "tsk_3", "tsk_1", "tsk_4"]);
    expect(ids("review")).toEqual([]);
    // The Board filter keeps only the chosen boards.
    expect(ids("queued", b.id)).toEqual(["tsk_5", "tsk_4"]);

    // Category mapping: a card's status category, and the status name when it differs.
    expect(categoryOf(controllerA.store, a2)).toBe("queued");
    expect(statusNote(controllerA.store, a2)).toBe("Ready");
    expect(statusNote(controllerA.store, a1)).toBeUndefined();
    // A drop target: the board's first status in the category, never Duplicate; none for B's review.
    expect(targetStatus(controllerA.store, "queued")?.id).toBe(aQueued.id);
    expect(targetStatus(controllerA.store, "done")?.id).toBe(aDone.id);
    expect(targetStatus(controllerB.store, "review")).toBeUndefined();

    // An event on board A moves its card to review; board B's cards are untouched.
    const heldB = controllerB.store.card(b4.id);
    const moved = { ...a1, status_id: aReview.id, version: 2 };
    controllerA.applyEvent(event(2, a.id, "item_moved", { item: moved, from_status: aQueued.id, reason: "move" }));
    controllerB.applyEvent(event(2, a.id, "item_moved", { item: moved, from_status: aQueued.id, reason: "move" }));
    expect(ids("review")).toEqual(["tsk_1"]);
    expect(ids("queued")).toEqual(["tsk_5", "tsk_2", "tsk_3", "tsk_4"]);
    expect(controllerB.store.card(b4.id)).toBe(heldB);
    expect(controllerB.store.card(moved.id)).toBeUndefined();
  });

  it("shows held cards up to the last server card, merged by version, so the order is exact across boards", async () => {
    const a = board("brd_a", "alpha");
    const b = board("brd_b", "beta");
    const aActive = status(a.id, "sts_aa", "Doing", "active", 1);
    const bActive = status(b.id, "sts_ba", "Doing", "active", 1);
    // Each board's own first page holds one low card and says more exist.
    const a1 = card(a.id, "tsk_1", aActive.id, "a0");
    const b2 = card(b.id, "tsk_2", bActive.id, "a0");
    const paged = (bd: Board, st: Status, items: ItemCard[]): BoardView => ({
      board: bd,
      cursor: cursor(1),
      columns: [{ status: st, items, total: 10, next: "more" }],
    });
    const controllerA = await loaded("alpha", paged(a, aActive, [a1]));
    const controllerB = await loaded("beta", paged(b, bActive, [b2]));
    const boards: UnifiedBoard[] = [
      { id: a.id, slug: a.slug, name: a.name, order: 0, store: controllerA.store },
      { id: b.id, slug: b.slug, name: b.name, order: 1, store: controllerB.store },
    ];
    const controllers = new Map([[a.id, controllerA], [b.id, controllerB]]);
    const column: ServerColumn = newServerColumn();
    const ids = (): string[] =>
      unifiedColumn(boards, "active", undefined, { kind: "server", through: column.through }).map((entry) => entry.id);
    const page = (items: ItemCard[], seq: number, next?: string): void =>
      applyServerPage(
        column,
        { items, cursor: cursor(seq), ...(next === undefined ? {} : { next }) },
        (id) => boards.find((entry) => entry.id === id),
        (entry, cards, at) => controllers.get(entry.id)?.applyForeignCards(cards, at) ?? false,
      );

    // Before the first page, nothing is known to be in order.
    expect(serverHasMore(column)).toBe(true);
    expect(ids()).toEqual([]);

    // Page 1: an urgent card past board A's loaded range, then board B's high
    // one, then a card of a board not shown (skipped). The boards' own low
    // cards sort after the last card shown, so they wait for a later page.
    const a3 = card(a.id, "tsk_3", aActive.id, "a9", "urgent");
    const b4 = card(b.id, "tsk_4", bActive.id, "a5", "high");
    const other = card("brd_other", "tsk_9", "sts_other", "a0", "medium");
    page([a3, b4, other], 2, "p2");
    expect(controllerA.store.columnIds(aActive.id)).not.toContain(a3.id);
    expect(ids()).toEqual(["tsk_3", "tsk_4"]);

    page([other], 2, "p3");
    expect(ids()).toEqual(["tsk_3", "tsk_4"]);

    // A live event raises a card neither page loaded above the last shown card: it shows.
    const a5: ItemCard = { ...card(a.id, "tsk_5", aActive.id, "a7", "urgent", 2), status_category: "active" };
    controllerA.applyEvent(event(3, a.id, "item_updated", { item: a5, fields: ["priority"] }));
    expect(ids()).toEqual(["tsk_5", "tsk_3", "tsk_4"]);
    // One lowered below it leaves the column until a page reaches it.
    controllerA.applyEvent(event(4, a.id, "item_updated", { item: { ...a3, priority: "low", version: 2 }, fields: ["priority"] }));
    expect(ids()).toEqual(["tsk_5", "tsk_4"]);

    // The last page: an older copy of a card loses to the held version, and
    // every held card in the category shows, in order.
    page([{ ...a3, version: 1 }, a1, b2], 2);
    expect(serverHasMore(column)).toBe(false);
    expect(controllerA.store.card(a3.id)?.priority).toBe("low");
    expect(ids()).toEqual(["tsk_5", "tsk_4", "tsk_3", "tsk_1", "tsk_2"]);

    // A re-rank of board A's column changes ranks without versions: its held
    // cards keep showing (a stale rank is not hidden), and the reloaded
    // server page's equal versions bring the fresh ranks, which reorder them.
    const a6 = card(a.id, "tsk_6", aActive.id, "a8", "urgent");
    page([a6], 4);
    expect(ids()).toEqual(["tsk_5", "tsk_6", "tsk_4", "tsk_3", "tsk_1", "tsk_2"]);
    controllerA.applyEvent(event(5, a.id, "column_reranked", { status_id: aActive.id }));
    expect(ids()).toEqual(["tsk_5", "tsk_6", "tsk_4", "tsk_3", "tsk_1", "tsk_2"]);
    resetServerColumn(column);
    page([other], 5, "p2");
    expect(column.through).toBeNull();
    expect(ids()).toEqual([]);
    page([{ ...a6, rank: "b1" }, { ...a5, rank: "b9" }, b4, { ...a3, priority: "low", version: 2, rank: "b5" }, { ...a1, rank: "b0" }, b2], 5);
    expect(controllerA.store.card(a5.id)?.rank).toBe("b9");
    expect(ids()).toEqual(["tsk_6", "tsk_5", "tsk_4", "tsk_3", "tsk_1", "tsk_2"]);

    resetServerColumn(column);
    page([], 5);
    const fresh = card(a.id, "tsk_10", aActive.id, "c0");
    controllerA.applyEvent(event(6, a.id, "item_created", { item: fresh }));
    expect(ids()).toContain(fresh.id);
    expect(serverHasMore(column)).toBe(false);
    expect(column.through).toBeUndefined();
  });
});

function summary(id: string, slug: string): BoardSummary {
  return {
    id,
    slug,
    name: slug.toUpperCase(),
    instructions_version: 1,
    version: 1,
    created_by: { id: "agt_test", name: "test" },
    created_at: 1,
    updated_at: 1,
  };
}

function cardWithCategory(boardId: string, id: string, statusId: string, rank: string, category: StatusCategory): ItemCard {
  return { ...card(boardId, id, statusId, rank), status_category: category };
}

describe("lazy board init (initFromSummary / applyLightBoard)", () => {
  it("emits ZERO get_board_view calls when N boards are opened via initFromSummary", async () => {
    let getBoardViewCalls = 0;
    const rpc: Rpc = <M extends MethodName>(method: M) => {
      if (method === "get_board_view") getBoardViewCalls++;
      return new Promise(() => undefined) as ReturnType<Rpc>;
    };
    const sumA = summary("brd_a", "alpha");
    const sumB = summary("brd_b", "beta");
    const controllerA = new BoardController(rpc, sumA.id);
    const controllerB = new BoardController(rpc, sumB.id);

    // Simulate what applyServerPage callback does: call initFromSummary with
    // a cursor from a get_unified_column page result.
    const col: Cursor = "dbs_store1.5.test";
    controllerA.initFromSummary(sumA, col);
    controllerB.initFromSummary(sumB, col);

    expect(getBoardViewCalls).toBe(0);
    expect(controllerA.store.storeId).toBe("dbs_store1");
    expect(controllerB.store.storeId).toBe("dbs_store1");
    expect(controllerA.store.hasLightInit).toBe(true);
    expect(controllerB.store.hasLightInit).toBe(true);
    // The board field is set from the summary.
    expect(controllerA.store.board()?.id).toBe(sumA.id);
    expect(controllerB.store.board()?.id).toBe(sumB.id);

    controllerA.dispose();
    controllerB.dispose();
  });

  it("applyForeignCards merges cards into synthetic status columns after initFromSummary", () => {
    let getBoardViewCalls = 0;
    const rpc: Rpc = <M extends MethodName>(method: M) => {
      if (method === "get_board_view") getBoardViewCalls++;
      return new Promise(() => undefined) as ReturnType<Rpc>;
    };
    const sumA = summary("brd_a", "alpha");
    const col: Cursor = "dbs_store1.5.test";
    const controllerA = new BoardController(rpc, sumA.id);
    controllerA.initFromSummary(sumA, col);

    // Cards from a get_unified_column page carry status_category.
    const c1 = cardWithCategory(sumA.id, "tsk_1", "sts_active1", "a0", "active");
    const c2 = cardWithCategory(sumA.id, "tsk_2", "sts_queued1", "a0", "queued");
    const result = controllerA.applyForeignCards([c1, c2], col);
    expect(result).toBe(true);
    expect(getBoardViewCalls).toBe(0);

    // Synthetic statuses were created for each category seen.
    const statuses = controllerA.store.statuses();
    expect(statuses.some((s) => s.id === "sts_active1" && s.category === "active")).toBe(true);
    expect(statuses.some((s) => s.id === "sts_queued1" && s.category === "queued")).toBe(true);

    // Cards are held and can be found.
    expect(controllerA.store.card(c1.id)).toBeDefined();
    expect(controllerA.store.card(c2.id)).toBeDefined();

    // unifiedColumn can enumerate them (synthetic statuses are populated).
    const boards: UnifiedBoard[] = [{ id: sumA.id, slug: sumA.slug, name: sumA.name, order: 0, store: controllerA.store }];
    const serverCol: ServerColumn = { ...newServerColumn(), through: undefined };
    const activeIds = unifiedColumn(boards, "active", undefined, { kind: "server", through: serverCol.through }).map((e) => e.id);
    expect(activeIds).toContain(c1.id);

    controllerA.dispose();
  });

  it("hasLightInit clears when a full snapshot is applied", async () => {
    const a = board("brd_a", "alpha");
    const sumA = summary("brd_a", "alpha");
    const aActive = status(a.id, "sts_aa", "Active", "active", 1);
    const snapshot: BoardView = { board: a, cursor: "dbs_store1.10.snap", columns: [{ status: aActive, items: [], total: 0 }] };
    let resolved = false;
    const rpc: Rpc = <M extends MethodName>(method: M) =>
      (method === "get_board_view" ? (resolved = true, Promise.resolve(snapshot)) : new Promise(() => undefined)) as ReturnType<Rpc>;

    const col: Cursor = "dbs_store1.5.test";
    const controllerA = new BoardController(rpc, sumA.id);
    controllerA.initFromSummary(sumA, col);
    expect(controllerA.store.hasLightInit).toBe(true);

    // Trigger a full load; the snapshot clears lightInit.
    await controllerA.load();
    expect(resolved).toBe(true);
    expect(controllerA.store.hasLightInit).toBe(false);
    expect(controllerA.store.storeId).toBe("dbs_store1");

    controllerA.dispose();
  });

  it("places live SSE item_created events into synthetic columns on an empty light-init board", () => {
    const rpc: Rpc = () => new Promise(() => undefined) as ReturnType<Rpc>;
    const sumA = summary("brd_empty", "empty");
    const col = cursor(5);
    const controllerA = new BoardController(rpc, sumA.id);
    controllerA.initFromSummary(sumA, col);
    expect(controllerA.store.hasLightInit).toBe(true);
    expect(controllerA.store.statuses()).toHaveLength(0);

    const fresh = cardWithCategory(sumA.id, "tsk_live", "sts_live_active", "a0", "active");
    controllerA.applyEvent(event(6, sumA.id, "item_created", { item: fresh }));

    expect(controllerA.store.card(fresh.id)).toBeDefined();
    const boards: UnifiedBoard[] = [{ id: sumA.id, slug: sumA.slug, name: sumA.name, order: 0, store: controllerA.store }];
    const activeIds = unifiedColumn(boards, "active", undefined, { kind: "server", through: undefined }).map((e) => e.id);
    expect(activeIds).toContain(fresh.id);
    controllerA.dispose();
  });

  it("ensureLightStatuses and ensureLightLabels populate real status names and labels without get_board_view", async () => {
    let getBoardViewCalls = 0;
    const sumA = summary("brd_a", "alpha");
    const todoStatus = status(sumA.id, "sts_todo", "Todo", "queued", 2);
    const activeStatus = status(sumA.id, "sts_active", "In Progress", "active", 1);
    const rpc: Rpc = <M extends MethodName>(method: M) => {
      if (method === "get_board_view") getBoardViewCalls += 1;
      if (method === "list_statuses") {
        return Promise.resolve({ statuses: [todoStatus, activeStatus], cursor: cursor(6) }) as ReturnType<Rpc>;
      }
      if (method === "list_labels") {
        return Promise.resolve({
          items: [{ id: "lbl_1", board_id: sumA.id, name: "bug", color: "#f00", applies_to: "both" }],
          cursor: cursor(6),
        }) as ReturnType<Rpc>;
      }
      return new Promise(() => undefined) as ReturnType<Rpc>;
    };

    const controller = new BoardController(rpc, sumA.id);
    controller.initFromSummary(sumA, cursor(5));
    const c1 = cardWithCategory(sumA.id, "tsk_1", "sts_todo", "a0", "queued");
    const entry = { ...sumA, order: 0, store: controller.store };
    const column = newServerColumn();
    applyServerPage(
      column,
      { items: [c1], cursor: cursor(5), next: "more" },
      () => entry,
      (_, cards, at) => controller.applyForeignCards(cards, at),
    );
    const rows = () => unifiedColumn([entry], "queued", undefined, { kind: "server", through: column.through });
    expect(rows()).toHaveLength(1);
    expect(controller.store.hasRealStatuses).toBe(false);
    expect(statusNote(controller.store, c1)).toBeUndefined();

    await controller.ensureLightStatuses();
    await controller.ensureLightLabels();
    expect(getBoardViewCalls).toBe(0);
    expect(controller.store.hasLightInit).toBe(true);
    expect(controller.store.hasRealStatuses).toBe(true);
    expect(statusNote(controller.store, c1)).toBe("Todo");
    expect(rows()).toHaveLength(1);
    expect(controller.store.card(c1.id)).toBeDefined();
    expect(controller.store.label("lbl_1")?.name).toBe("bug");
    expect(targetStatus(controller.store, "active")?.id).toBe("sts_active");
    controller.dispose();
  });
});
