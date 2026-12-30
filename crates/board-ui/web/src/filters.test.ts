import { describe, expect, it } from "vitest";
import type { ItemCard } from "./api/types";
import { filtersActive, isStale, matchesFilters, sortByActivity, type CardFilters } from "./filters";
import { parsePrFilter } from "./pullRequests";

function card(patch: Partial<ItemCard> = {}): ItemCard {
  return {
    id: "tsk_1",
    board_id: "brd_b",
    kind: "task",
    number: 1,
    title: "Task",
    status_id: "sts_a",
    rank: "U",
    subscriber_count: 0,
    priority: "none",
    version: 1,
    comment_count: 0,
    created_by: { id: "agt_h", name: "human" },
    created_at: 1,
    updated_at: 1,
    status_changed_at: 1,
    ...patch,
  };
}

const none: CardFilters = { label: "", project: "", pr: null };

describe("board filters", () => {
  const api7 = card({ pull_requests: ["acme/api#7"], labels: ["lbl_bug"], project_id: "prj_1" });
  const web3 = card({ pull_requests: ["acme/web#3"] });
  const bare = card();

  it("uses the later owner clock for stale and oldest-first, including legacy cards", () => {
    const owner = { id: "agt_h", name: "human" };
    const legacy = card({ owner, owner_active_at: 20 });
    const assigned = card({ id: "tsk_2", owner, owner_assigned_at: 30 });
    const acted = card({ ...assigned, owner_active_at: 10 });
    expect(isStale(legacy, 10, 40)).toBe(true);
    expect(isStale(assigned, 10, 40)).toBe(false);
    expect(isStale(acted, 10, 40)).toBe(false);
    expect(isStale(assigned, 10, 41)).toBe(true);
    expect(sortByActivity([acted.id, legacy.id], (id) => id === acted.id ? acted : legacy)).toEqual([legacy.id, acted.id]);
  });

  it("uses the renewed assignment of a reopened card for stale and activity sort", () => {
    const owner = { id: "agt_h", name: "human" };
    const before = card({ owner, owner_assigned_at: 10, owner_active_at: 20, status_category: "done" });
    const reopened = card({ ...before, owner_assigned_at: 40, status_category: "active" });
    const other = card({ id: "tsk_2", owner, owner_active_at: 30 });
    expect(isStale(before, 10, 50)).toBe(true);
    expect(isStale(reopened, 10, 50)).toBe(false);
    const order = (shown: ItemCard) => sortByActivity([shown.id, other.id], (id) => id === shown.id ? shown : other);
    expect(order(before)).toEqual([before.id, other.id]);
    expect(order(reopened)).toEqual([other.id, reopened.id]);
  });

  it("combines the PR filter with the label and project filters", () => {
    const repo = parsePrFilter("acme/api");
    expect(matchesFilters(api7, { label: "lbl_bug", project: "prj_1", pr: repo })).toBe(true);
    expect(matchesFilters(api7, { label: "lbl_other", project: "", pr: repo })).toBe(false);
    expect(matchesFilters(api7, { label: "", project: "none", pr: repo })).toBe(false);
    expect(matchesFilters(web3, { label: "", project: "none", pr: parsePrFilter("acme/web") })).toBe(true);
  });
});
