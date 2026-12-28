import { describe, expect, it, vi } from "vitest";
import type { Board, BoardView, Cursor, EventEnvelope, ItemCard, ItemId, MethodName, ParamsOf, Priority, Rpc, Status, StatusCategory, StatusId } from "../api/types";
import { ApiError } from "../api/client";
import { BoardController } from "./controller";
import { safeFilterError } from "./boardFilter";
import { UnifiedFilterController, unifiedFiltersToServerText, type UnifiedFilterState } from "./unifiedFilter";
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

// ---------------------------------------------------------------------------
// unifiedFiltersToServerText
// ---------------------------------------------------------------------------

const baseState = (): UnifiedFilterState => ({
  mine: false,
  status: "",
  priority: "",
  labelName: "",
  prFilter: null,
  staleMs: 0,
});

describe("unifiedFiltersToServerText", () => {
  it("returns empty string when nothing is set", () => {
    expect(unifiedFiltersToServerText(baseState(), "")).toBe("");
  });

  it("adds owner:@me when mine is true", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), mine: true }, "")).toBe("owner:@me");
  });

  it("adds priority filter", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), priority: "urgent" }, "")).toBe("priority:urgent");
  });

  it("adds status-category for a known workflow category", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), status: "active" }, "")).toBe("status-category:active");
  });

  it("omits board-specific status (contains colon)", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), status: "brd_a:sts_1" }, "")).toBe("");
  });

  it("quotes the label name", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), labelName: "My Label" }, "")).toBe(`label:"My Label"`);
  });

  it("adds stale:1d for 24+ hours", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), staleMs: 86_400_000 }, "")).toBe("stale:1d");
  });

  it("adds stale:4h for 4+ hours", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), staleMs: 14_400_000 }, "")).toBe("stale:4h");
  });

  it("adds stale:1h for less than 4 hours", () => {
    expect(unifiedFiltersToServerText({ ...baseState(), staleMs: 3_600_000 }, "")).toBe("stale:1h");
  });

  it("appends q as a bare word", () => {
    expect(unifiedFiltersToServerText(baseState(), "foo")).toBe("foo");
  });

  it("quotes q when it contains special characters", () => {
    const result = unifiedFiltersToServerText(baseState(), "foo:bar");
    expect(result).toBe(`title:"foo:bar"`);
  });

  it("combines mine, priority, status, label and q", () => {
    const state: UnifiedFilterState = { ...baseState(), mine: true, priority: "high", status: "active", labelName: "bug" };
    const result = unifiedFiltersToServerText(state, "search");
    expect(result).toBe(`owner:@me priority:high status-category:active label:"bug" search`);
  });
});

// ---------------------------------------------------------------------------
// UnifiedFilterController
// ---------------------------------------------------------------------------

type RpcCall = { method: string; params: unknown };

function makeRpc(
  handler: (method: string, params: unknown, signal?: AbortSignal) => Promise<unknown>,
): { rpc: Rpc; calls: RpcCall[] } {
  const calls: RpcCall[] = [];
  const rpc = vi.fn(<M extends MethodName>(method: M, params: ParamsOf<M>, signal?: AbortSignal) => {
    calls.push({ method, params });
    return handler(method, params, signal) as ReturnType<Rpc>;
  }) as unknown as Rpc;
  return { rpc, calls };
}

function groupsPage(groups: Array<{ key: string; total: number; items?: ItemCard[]; next?: string }>): object {
  return { groups, items: [], cursor: cursor(10) };
}

describe("UnifiedFilterController", () => {
  it("is inactive before setFilter is called", () => {
    const { rpc } = makeRpc(() => Promise.resolve(groupsPage([])));
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    expect(ctrl.active).toBe(false);
    expect(ctrl.loading).toBe(false);
    ctrl.dispose();
  });

  it("calls query_items with all_boards scope when chosen is empty", async () => {
    const a1 = card("brd_a", "tsk_1", "sts_1", "a0");
    const { rpc, calls } = makeRpc((method) =>
      method === "parse_filter"
        ? Promise.resolve({ canonical: "owner:@me", filter: null, classes: [] })
        : Promise.resolve(groupsPage([{ key: "active", total: 1, items: [a1] }])),
    );
    const seeded: ItemCard[] = [];
    const ctrl = new UnifiedFilterController(rpc, (cards) => seeded.push(...cards), () => undefined);
    await ctrl.setFilter("owner:@me", { all_boards: true });

    const qi = calls.find((c) => c.method === "query_items");
    expect(qi).toBeDefined();
    expect(qi!.params).toMatchObject({
      all_boards: true,
      group_by: "status_category",
      order: "unified",
      filter: "owner:@me",
    });
    expect(ctrl.idsFor("active")).toEqual(["tsk_1"]);
    expect(ctrl.total("active")).toBe(1);
    expect(seeded.map((c) => c.id)).toContain("tsk_1");
    ctrl.dispose();
  });

  it("calls query_items with explicit boards scope", async () => {
    const { rpc, calls } = makeRpc((method) =>
      method === "parse_filter"
        ? Promise.resolve({ canonical: "priority:urgent", filter: null, classes: [] })
        : Promise.resolve(groupsPage([])),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("priority:urgent", { boards: ["brd_a", "brd_b"] });

    const qi = calls.find((c) => c.method === "query_items");
    expect(qi!.params).toMatchObject({ boards: ["brd_a", "brd_b"], group_by: "status_category" });
    ctrl.dispose();
  });

  it("clears groups and queries again when filter text changes", async () => {
    let queryCount = 0;
    const { rpc } = makeRpc((method) => {
      if (method === "query_items") queryCount++;
      return Promise.resolve(method === "parse_filter"
        ? { canonical: "", filter: null, classes: [] }
        : groupsPage([]));
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(queryCount).toBe(1);
    await ctrl.setFilter("priority:high", { all_boards: true });
    expect(queryCount).toBe(2);
    expect(ctrl.idsFor("active")).toEqual([]);
    ctrl.dispose();
  });

  it("clears groups and queries again when scope changes", async () => {
    let queryCount = 0;
    const { rpc } = makeRpc((method) => {
      if (method === "query_items") queryCount++;
      return Promise.resolve(method === "parse_filter"
        ? { canonical: "", filter: null, classes: [] }
        : groupsPage([]));
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("owner:@me", { all_boards: true });
    expect(queryCount).toBe(1);
    await ctrl.setFilter("owner:@me", { boards: ["brd_a"] });
    expect(queryCount).toBe(2);
    ctrl.dispose();
  });

  it("deactivates when given an empty filter text", async () => {
    const { rpc } = makeRpc((method) =>
      Promise.resolve(method === "parse_filter"
        ? { canonical: "", filter: null, classes: [] }
        : groupsPage([])),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(ctrl.active).toBe(true);
    await ctrl.setFilter("", { all_boards: true });
    expect(ctrl.active).toBe(false);
    ctrl.dispose();
  });

  it("paginates a category via loadMoreFiltered", async () => {
    const a1 = card("brd_a", "tsk_1", "sts_1", "a0");
    const a2 = card("brd_a", "tsk_2", "sts_1", "a1");
    let callCount = 0;
    const { rpc } = makeRpc((method, params) => {
      if (method === "parse_filter") return Promise.resolve({ canonical: "", filter: null, classes: [] });
      callCount++;
      if (callCount === 1) {
        return Promise.resolve(groupsPage([{ key: "active", total: 2, items: [a1], next: "tok_next" }]));
      }
      // Pagination call: returns a flat page
      expect((params as Record<string, unknown>).group).toBe("active");
      return Promise.resolve({ items: [a2], next: undefined, cursor: cursor(11) });
    });
    const seeded: ItemCard[] = [];
    const ctrl = new UnifiedFilterController(rpc, (cards) => seeded.push(...cards), () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(ctrl.idsFor("active")).toEqual(["tsk_1"]);
    expect(ctrl.hasMore("active")).toBe(true);

    await ctrl.loadMoreFiltered("active");
    expect(ctrl.idsFor("active")).toEqual(["tsk_1", "tsk_2"]);
    expect(ctrl.hasMore("active")).toBe(false);
    expect(seeded.map((c) => c.id)).toContain("tsk_2");
    ctrl.dispose();
  });

  it("tombstones deleted items and adjusts totals", async () => {
    const a1 = card("brd_a", "tsk_1", "sts_1", "a0");
    const { rpc } = makeRpc((method) =>
      Promise.resolve(method === "parse_filter"
        ? { canonical: "", filter: null, classes: [] }
        : groupsPage([{ key: "active", total: 2, items: [a1], next: "tok" }])),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(ctrl.idsFor("active")).toEqual(["tsk_1"]);
    expect(ctrl.total("active")).toBe(2);

    const del: EventEnvelope = { cursor: cursor(2), seq: 2, at: 2, actor: "agt_x", actor_name: "x", board: "brd_a", item: "tsk_1" as ItemId, kind: "item_deleted", data: {} };
    ctrl.applyEvent(del);
    expect(ctrl.idsFor("active")).toEqual([]);
    expect(ctrl.total("active")).toBe(1);
    ctrl.dispose();
  });

  it("ignores events from boards outside an explicit scope", async () => {
    const { rpc, calls } = makeRpc((method) =>
      Promise.resolve(method === "parse_filter"
        ? { canonical: "", filter: null, classes: [] }
        : groupsPage([])),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { boards: ["brd_a"] });
    const initialQueryCount = calls.filter((c) => c.method === "query_items").length;

    const otherBoardEvent: EventEnvelope = { cursor: cursor(3), seq: 3, at: 3, actor: "agt_x", actor_name: "x", board: "brd_b", kind: "item_updated", data: {} };
    ctrl.applyEvent(otherBoardEvent);
    // No new query triggered for brd_b
    expect(calls.filter((c) => c.method === "query_items").length).toBe(initialQueryCount);
    ctrl.dispose();
  });

  it("dispose aborts a pending query", async () => {
    let aborted = false;
    const { rpc } = makeRpc((_method, _params, signal) => {
      return new Promise((_resolve, reject) => {
        signal?.addEventListener("abort", () => {
          aborted = true;
          reject(new DOMException("aborted", "AbortError"));
        });
      });
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    void ctrl.setFilter("label:bug", { all_boards: true });
    ctrl.dispose();
    await Promise.resolve();
    expect(aborted).toBe(true);
  });

  it("emits status clause when statusName is resolved for a board status", () => {
    expect(unifiedFiltersToServerText({
      mine: true,
      status: "brd_a:sts_1",
      statusName: "In Progress",
      priority: "",
      labelName: "",
      prFilter: null,
      staleMs: 0,
    }, "")).toBe('owner:@me status:"In Progress"');
  });

  it("reports loaded=true after a successful query and treats empty board scope as inactive", async () => {
    const { rpc, calls } = makeRpc((method) =>
      Promise.resolve(method === "parse_filter"
        ? { canonical: "", filter: null, classes: [] }
        : groupsPage([{ key: "active", total: 1, items: [card("brd_a", "tsk_1", "sts_1", "a0")] }])),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    expect(ctrl.loaded).toBe(false);
    await ctrl.setFilter("label:bug", { boards: [] });
    expect(ctrl.active).toBe(false);
    expect(calls.length).toBe(0);

    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(ctrl.loaded).toBe(true);
    expect(ctrl.total("active")).toBe(1);
    expect(ctrl.total("backlog")).toBe(undefined);
    ctrl.dispose();
  });

  it("retries a failed group page when loadMoreFiltered is called with force=true", async () => {
    const a1 = card("brd_a", "tsk_1", "sts_1", "a0");
    const a2 = card("brd_a", "tsk_2", "sts_1", "a1");
    let pageCalls = 0;
    const { rpc } = makeRpc((method, params) => {
      if (method === "parse_filter") return Promise.resolve({ canonical: "", filter: null, classes: [] });
      if ((params as Record<string, unknown>).group === undefined) {
        return Promise.resolve(groupsPage([{ key: "active", total: 2, items: [a1], next: "tok_next" }]));
      }
      pageCalls++;
      if (pageCalls === 1) return Promise.reject(new Error("boom"));
      return Promise.resolve({ items: [a2], next: undefined, cursor: cursor(12) });
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });
    await ctrl.loadMoreFiltered("active");
    expect(ctrl.groupError("active")).toBe("Could not filter tasks.");
    // Non-forced call stays blocked while groupError is set.
    await ctrl.loadMoreFiltered("active", false);
    expect(pageCalls).toBe(1);
    // Forced retry clears groupError and loads the page.
    await ctrl.loadMoreFiltered("active", true);
    expect(pageCalls).toBe(2);
    expect(ctrl.groupError("active")).toBe(undefined);
    expect(ctrl.idsFor("active")).toEqual(["tsk_1", "tsk_2"]);
    ctrl.dispose();
  });

  it("loading is false at the time onChange fires for an empty query result", async () => {
    let loadingAtChange: boolean | undefined;
    const { rpc } = makeRpc((method) =>
      Promise.resolve(method === "parse_filter"
        ? { canonical: "", filter: null, classes: [] }
        : groupsPage([])),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => { loadingAtChange = ctrl.loading; });
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(loadingAtChange).toBe(false);
    ctrl.dispose();
  });

  it("loading is false at the time onChange fires when the initial query fails", async () => {
    let loadingAtChange: boolean | undefined;
    const { rpc } = makeRpc((method) =>
      method === "parse_filter"
        ? Promise.resolve({ canonical: "", filter: null, classes: [] })
        : Promise.reject(new Error("network error")),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => { loadingAtChange = ctrl.loading; });
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(loadingAtChange).toBe(false);
    expect(ctrl.error).toBe("Could not filter tasks.");
    ctrl.dispose();
  });

  it("sets truncated when groups_truncated is true in the query result", async () => {
    const { rpc } = makeRpc((method) =>
      method === "parse_filter"
        ? Promise.resolve({ canonical: "", filter: null, classes: [] })
        : Promise.resolve({ groups: [], items: [], cursor: cursor(10), groups_truncated: true }),
    );
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(ctrl.truncated).toBe(true);
    ctrl.dispose();
  });

  it("ignores a stale response when a newer query has already completed", async () => {
    let resolveStale!: (v: object) => void;
    const staleQuery = new Promise<object>((res) => { resolveStale = res; });
    let queryCount = 0;
    const a1 = card("brd_a", "tsk_1", "sts_1", "a0");
    const { rpc } = makeRpc((method) => {
      if (method === "parse_filter") return Promise.resolve({ canonical: "", filter: null, classes: [] });
      queryCount++;
      if (queryCount === 1) return staleQuery;
      return Promise.resolve(groupsPage([{ key: "active", total: 1, items: [a1] }]));
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    const first = ctrl.setFilter("label:bug", { all_boards: true });
    const second = ctrl.setFilter("priority:high", { all_boards: true });
    await second;
    // Now resolve the stale first result with conflicting data.
    resolveStale(groupsPage([{ key: "active", total: 99 }]));
    await first;
    // The second (newer) result wins.
    expect(ctrl.total("active")).toBe(1);
    ctrl.dispose();
  });

  it("SSE item_updated events coalesce into a single re-query after the in-flight query settles", async () => {
    let queryCount = 0;
    let resolveFirst!: (v: object) => void;
    const firstQuery = new Promise<object>((res) => { resolveFirst = res; });
    const { rpc } = makeRpc((method) => {
      if (method === "parse_filter") return Promise.resolve({ canonical: "", filter: null, classes: [] });
      queryCount++;
      if (queryCount === 1) return firstQuery;
      return Promise.resolve(groupsPage([{ key: "active", total: 5 }]));
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    const setFilterDone = ctrl.setFilter("label:bug", { all_boards: true });
    // Two item_updated events arrive while the first query is in flight.
    const ev: EventEnvelope = { cursor: cursor(2), seq: 2, at: 2, actor: "agt_x", actor_name: "x", board: "brd_a", kind: "item_updated", data: {} };
    ctrl.applyEvent(ev);
    ctrl.applyEvent(ev);
    expect(queryCount).toBe(1); // No new query while first is in flight.
    resolveFirst(groupsPage([]));
    await setFilterDone;
    // settle triggers exactly one re-query for both coalesced events.
    expect(queryCount).toBe(2);
    ctrl.dispose();
  });

  it("refresh re-runs the active query", async () => {
    let queryCount = 0;
    const { rpc } = makeRpc((method) => {
      if (method === "parse_filter") return Promise.resolve({ canonical: "", filter: null, classes: [] });
      queryCount++;
      return Promise.resolve(groupsPage([]));
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(queryCount).toBe(1);
    ctrl.refresh();
    expect(queryCount).toBe(2);
    ctrl.dispose();
  });

  it("onNotice receives error text with token-shaped content redacted", async () => {
    const prefix = ["b", "a", "t", "_"].join("");
    const body = "e6".repeat(26);
    const synthetic = `${prefix}${body}`;
    const notices: string[] = [];
    const { rpc } = makeRpc((method) =>
      method === "parse_filter"
        ? Promise.resolve({ canonical: "", filter: null, classes: [] })
        : Promise.reject(new ApiError({ code: "unavailable", message: `filter failed: ${synthetic}`, retryable: true }, 503)),
    );
    const ctrl = new UnifiedFilterController(
      rpc,
      () => undefined,
      () => undefined,
      (msg) => notices.push(msg),
    );
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(notices.length).toBeGreaterThan(0);
    expect(notices[0]).not.toContain(body);
    expect(notices[0]).toContain(prefix);
    expect(ctrl.error).not.toContain(body);
    ctrl.dispose();
  });

  it("pagingGroup tracks in-flight per-group pagination and notifies onChange", async () => {
    let resolvePage!: (value: unknown) => void;
    const changes: boolean[] = [];
    const { rpc } = makeRpc((method, params) => {
      if (method === "parse_filter") {
        return Promise.resolve({ canonical: "", filter: null, classes: [] });
      }
      if ((params as { after?: string }).after) {
        return new Promise((res) => { resolvePage = res; });
      }
      return Promise.resolve(groupsPage([
        { key: "active", total: 2, items: [card("brd_a", "tsk_1", "st_1", "a0")], next: "tok_2" },
      ]));
    });
    const ctrl = new UnifiedFilterController(
      rpc,
      () => undefined,
      () => changes.push(ctrl.pagingGroup("active")),
    );
    await ctrl.setFilter("label:bug", { all_boards: true });
    expect(ctrl.pagingGroup("active")).toBe(false);
    changes.length = 0;

    const pending = ctrl.loadMoreFiltered("active");
    expect(ctrl.pagingGroup("active")).toBe(true);
    expect(changes).toEqual([true]);

    resolvePage({ items: [card("brd_a", "tsk_2", "st_1", "a1")], cursor: "c2" });
    await pending;
    expect(ctrl.pagingGroup("active")).toBe(false);
    expect(changes).toEqual([true, false]);
    expect(ctrl.idsFor("active")).toEqual(["tsk_1", "tsk_2"]);
    ctrl.dispose();
  });

  it("stale page cleanup does not clear a newer generation's pagingGroup busy state", async () => {
    const pendingPages: Array<{ resolve: (v: unknown) => void; reject: (e: unknown) => void }> = [];
    const { rpc } = makeRpc((method, params) => {
      if (method === "parse_filter") {
        return Promise.resolve({ canonical: "", filter: null, classes: [] });
      }
      if ((params as { after?: string }).after) {
        return new Promise((resolve, reject) => { pendingPages.push({ resolve, reject }); });
      }
      return Promise.resolve(groupsPage([
        { key: "active", total: 2, items: [card("brd_a", "tsk_1", "st_1", "a0")], next: "tok_2" },
      ]));
    });
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => undefined);
    await ctrl.setFilter("label:bug", { all_boards: true });

    // Start page 1 in generation 1, then reset filter to generation 2 before it settles.
    const oldPage = ctrl.loadMoreFiltered("active");
    expect(ctrl.pagingGroup("active")).toBe(true);
    await ctrl.setFilter("label:ops", { all_boards: true });
    expect(ctrl.pagingGroup("active")).toBe(false);

    // Start page 2 in generation 2, then reject the obsolete generation-1 request.
    const newPage = ctrl.loadMoreFiltered("active");
    expect(ctrl.pagingGroup("active")).toBe(true);
    pendingPages[0]!.reject(new Error("aborted old page"));
    await oldPage;

    // Generation 2's busy state must stay true until its own request completes.
    expect(ctrl.pagingGroup("active")).toBe(true);
    pendingPages[1]!.resolve({ items: [card("brd_a", "tsk_2", "st_1", "a1")], cursor: "c3" });
    await newPage;
    expect(ctrl.pagingGroup("active")).toBe(false);
    expect(ctrl.idsFor("active")).toEqual(["tsk_1", "tsk_2"]);
    ctrl.dispose();
  });

  it.each([false, true])("reconciles group errors with refreshed pages (API error: %s)", async (apiError) => {
    const prefix = ["b", "a", "t", "_"].join("");
    const body = "a7".repeat(26);
    const token = `${prefix}${body}`;
    const failure = (message: string): Error => apiError
      ? new ApiError({ code: "unavailable", message, retryable: false }, 503)
      : new Error(message);
    let failExtra = false;
    let failRefresh = false;
    let failQueued = true;
    const { rpc } = makeRpc((method, params) => {
      if (method === "parse_filter") {
        return Promise.resolve({ canonical: "", filter: null, classes: [] });
      }
      const after = (params as { after?: string }).after;
      if (after === "tok_queued") {
        return failQueued
          ? Promise.reject(failure(`Queued page: ${token}`))
          : Promise.resolve({ items: [card("brd_a", "tsk_4", "st_2", "a1")], cursor: "c2" });
      }
      if (after) {
        if (failExtra) {
          return Promise.reject(
            failure(`Active page: Bearer supersecret ${token} https://u:p@example.test/x?k=1\n  at stackFrame (x.ts:9)`),
          );
        }
        return Promise.resolve({ items: [card("brd_a", "tsk_2", "st_1", "a1")], cursor: "c2" });
      }
      if (failRefresh) {
        return Promise.reject(failure("Refresh: Authorization: Basic dXNlcjpwYXNz\n  at transport.ts:12"));
      }
      return Promise.resolve(groupsPage([
        { key: "active", total: 2, items: [card("brd_a", "tsk_1", "st_1", "a0")], next: "tok_2" },
        { key: "queued", total: 2, items: [card("brd_a", "tsk_3", "st_2", "a0")], next: "tok_queued" },
      ]));
    });
    const notices: string[] = [];
    let onChange = (): void => {};
    const ctrl = new UnifiedFilterController(rpc, () => undefined, () => onChange(), (m) => notices.push(m));
    const refresh = (): Promise<void> => {
      const changed = new Promise<void>((resolve) => { onChange = resolve; });
      ctrl.refresh();
      return changed;
    };
    await ctrl.setFilter("label:bug", { all_boards: true });
    await ctrl.loadMoreFiltered("active");
    expect(ctrl.idsFor("active")).toEqual(["tsk_1", "tsk_2"]);
    await ctrl.loadMoreFiltered("queued");
    expect(ctrl.groupError("queued")).toBe(apiError ? `Queued page: ${prefix}…` : "Could not filter tasks.");
    failQueued = false;

    // Background refresh fails on page 2 fetch: stored groupError must be scrubbed.
    failExtra = true;
    await refresh();
    expect(ctrl.groupError("queued")).toBeUndefined();
    await ctrl.loadMoreFiltered("queued");
    expect(ctrl.idsFor("queued")).toEqual(["tsk_3", "tsk_4"]);
    const gErr = ctrl.groupError("active")!;
    expect(gErr).toContain(apiError ? "Active page:" : "Could not filter tasks.");
    expect(gErr).not.toContain(body);
    expect(gErr).not.toContain("supersecret");
    expect(gErr).not.toContain("example.test");
    expect(gErr).not.toContain("stackFrame");

    // Failed top-level background refresh keeps retained rows and scrubs stored/notified error.
    failExtra = false;
    failRefresh = true;
    await refresh();
    expect(ctrl.idsFor("active")).toEqual(["tsk_1"]);
    expect(ctrl.groupError("active")).toBe(gErr);
    expect(ctrl.error).toContain(apiError ? "Refresh:" : "Could not filter tasks.");
    expect(ctrl.error).not.toContain("dXNlcjpwYXNz");
    expect(ctrl.error).not.toContain("transport.ts");
    expect(notices[notices.length - 1]).toBe(ctrl.error);

    // Retry recovers and clears the error.
    failRefresh = false;
    await refresh();
    expect(ctrl.error).toBeNull();
    expect(ctrl.groupError("active")).toBeUndefined();
    expect(ctrl.loaded).toBe(true);
    expect(safeFilterError({ opaque: "secret" })).toBe("Could not filter tasks.");
    // A non-ApiError failure never keeps its own text, only the fixed fallback.
    expect(safeFilterError(new Error("connect ECONNREFUSED 10.0.0.1:4740"))).toBe("Could not filter tasks.");
    expect(safeFilterError(new TypeError("Failed to fetch https://host.example/rpc"))).toBe("Could not filter tasks.");
    expect(safeFilterError("plain string failure")).toBe("Could not filter tasks.");
    // An ApiError keeps its first line, redacted.
    expect(safeFilterError(new ApiError({ code: "unavailable", message: "query is busy\nsecond line", retryable: true }, 503))).toBe("query is busy");
    ctrl.dispose();
  });
});
