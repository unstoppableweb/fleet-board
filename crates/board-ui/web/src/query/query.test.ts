// The shared vectors (crates/board-core/tests/vectors/filter-eval.json): the
// TypeScript evaluator must give the answers the Rust one gives
// (board_core::filter::eval), and the re-query trigger rules (live.ts).
import { describe, expect, it } from "vitest";
import type { ItemCard } from "../api/types";
import { evaluate } from "./evaluate";
import type { ResolvedCondition, ResolvedFilter } from "./filter";
import { cardDecides, requeryOn, TICK_MS, tickMs } from "./live";
import raw from "../../../../board-core/tests/vectors/filter-eval.json?raw";

interface Vectors {
  base: Record<string, unknown>;
  cases: { name: string; card: Record<string, unknown>; filter: ResolvedFilter; expect: boolean | null }[];
}

const vectors = JSON.parse(raw) as Vectors;

describe("shared filter vectors", () => {
  it("covers every card-evaluable predicate", () => {
    expect(vectors.cases.length).toBeGreaterThanOrEqual(60);
  });
  for (const vector of vectors.cases) {
    it(vector.name, () => {
      const card = { ...vectors.base, ...vector.card } as unknown as ItemCard;
      expect(evaluate(vector.filter, card)).toBe(vector.expect);
    });
  }
});

const condition = (field: ResolvedCondition["field"], cls: "card" | "server"): ResolvedCondition => ({ field, op: "is", values: { type: "none" }, class: cls });

describe("re-query trigger rules", () => {
  it("a card-only filter decides locally and never ticks", () => {
    const filter: ResolvedFilter = { all: [condition("owner", "card"), { any: [condition("priority", "card"), condition("blocked", "card")] }] };
    expect(cardDecides(filter)).toBe(true);
    expect(requeryOn(filter, "item_updated")).toBe(false);
    expect(tickMs(filter)).toBeNull();
  });
  it("only filters with a favorite condition re-query on private star changes", () => {
    const filter: ResolvedFilter = { all: [{ any: [condition("favorite", "server"), condition("owner", "card")] }] };
    expect(cardDecides(filter)).toBe(false);
    expect(requeryOn(filter, "favorites_changed")).toBe(true);
    expect(requeryOn(filter, "messages_read")).toBe(false);
    expect(requeryOn(filter, "message_received")).toBe(false);
    expect(requeryOn({ all: [condition("mentioned", "server")] }, "favorites_changed")).toBe(false);
    expect(requeryOn({ all: [condition("owner", "card")] }, "favorites_changed")).toBe(false);
    expect(tickMs(filter)).toBeNull();
  });
  it("title and mentions re-query on item writes, not on owner activity", () => {
    const filter: ResolvedFilter = { all: [condition("title", "server"), condition("mentioned", "server")] };
    expect(cardDecides(filter)).toBe(false);
    expect(requeryOn(filter, "item_updated")).toBe(true);
    expect(requeryOn(filter, "owner_activity")).toBe(false);
    expect(requeryOn(filter, "item_board_changed")).toBe(true);
    expect(requeryOn(filter, "comment_added")).toBe(true);
    expect(tickMs(filter)).toBeNull();
  });
  it("a mixed filter re-queries when a card-evaluable condition can change", () => {
    const filter: ResolvedFilter = { all: [condition("title", "server"), condition("owner", "card")] };
    for (const kind of ["owner_changed", "item_claimed", "item_released", "relations_changed", "subscribers_changed"]) {
      expect(requeryOn(filter, kind), kind).toBe(true);
    }
    expect(requeryOn(filter, "owner_activity")).toBe(false);
    expect(requeryOn({ all: [condition("owner", "card")] }, "owner_changed")).toBe(false);
  });
  it("relative times and staleness tick at most once a minute", () => {
    expect(tickMs({ all: [condition("updated", "server")] })).toBe(TICK_MS);
    expect(tickMs({ all: [condition("stale", "server")] })).toBe(TICK_MS);
    expect(tickMs({ all: [condition("updated", "card")] })).toBeNull();
    const stale: ResolvedFilter = { all: [condition("stale", "server")] };
    expect(requeryOn(stale, "owner_activity")).toBe(true);
    expect(requeryOn(stale, "item_moved")).toBe(true);
    expect(requeryOn(stale, "item_board_changed")).toBe(true);
  });
  it("a renamed label or status re-resolves the filter", () => {
    expect(requeryOn({ all: [condition("label", "card")] }, "label_updated")).toBe(true);
    expect(requeryOn({ all: [condition("status", "card")] }, "status_updated")).toBe(true);
    expect(requeryOn({ all: [condition("label", "card")] }, "status_updated")).toBe(false);
  });
});
