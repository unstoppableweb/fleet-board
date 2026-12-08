// The Waiting on you view's list: the newest successful list read (every
// page up to the cap), the address item's own read when the list lacks it,
// the selection's move when the selected row leaves, and the boards the view
// drops. Read ordering, tombstones and reset generations are race-sensitive,
// so committed (AGENTS.md, "Test policy" 3).
import { describe, expect, it } from "vitest";
import { onCleanup } from "solid-js";
import type { ItemCard, Rpc } from "../api/types";
import { Entries } from "../views/entries";
import { boardsToDrop, nextAfter, PAGE_CAP, rowsOf, WaitingPages } from "./triage";

const card = (i: number, since = i, version = 1): ItemCard =>
  ({ id: `itm_${i}`, board_id: "brd_a", number: i + 1, title: `t${i}`, version, waiting_since: since }) as unknown as ItemCard;
const ids = (cards: readonly { card: ItemCard }[]): string[] => cards.map((row) => row.card.id);
const flush = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0));

/** A `find_items` of `all`, one page of 50 per call; each answer waits until `release` while `hold` is on. */
const pagedRpc = (all: () => ItemCard[]) => {
  const pending: Array<() => void> = [];
  let hold = false;
  let reads = 0;
  const rpc = ((_method: string, params: { after?: string; limit: number }) => {
    reads++;
    const from = params.after === undefined ? 0 : Number(params.after);
    const items = all();
    const next = from + params.limit < items.length ? String(from + params.limit) : undefined;
    const page = { items: items.slice(from, from + params.limit), cursor: "c", ...(next === undefined ? {} : { next }) };
    return hold ? new Promise((resolve) => pending.push(() => resolve(page))) : Promise.resolve(page);
  }) as unknown as Rpc;
  return { rpc, reads: () => reads, setHold: (on: boolean) => (hold = on), release: () => pending.splice(0).forEach((go) => go()) };
};

describe("WaitingPages", () => {
  it("reads every page up to the cap, newest wait first, and says more wait past it", async () => {
    const fake = pagedRpc(() => Array.from({ length: 520 }, (_, i) => card(i)));
    let ok: boolean | null = null;
    const pages = new WaitingPages(fake.rpc, "me", (r) => (ok = r));
    pages.refresh();
    await expect.poll(() => ok).toBe(true);
    expect(pages.items).toHaveLength(PAGE_CAP * 50);
    expect(pages.more).toBe(true);
    expect(pages.items?.[0]?.id).toBe("itm_499");
    await pages.loadMore();
    expect(fake.reads()).toBe(PAGE_CAP);
    expect(pages.items).toHaveLength(500);
    pages.dispose();
  });

  it.each(["board", "inbox"] as const)("a read that started before a %s reset never publishes after it; the read after the reset does", async (stream) => {
    let list = [card(1), card(2)];
    const fake = pagedRpc(() => list);
    const told: boolean[] = [];
    const pages = new WaitingPages(fake.rpc, "me", (ok) => told.push(ok));
    fake.setHold(true);
    pages.refresh();
    await flush();
    // The reset: the old timeline's read is in flight; a new read is asked for.
    list = [card(3)];
    if (stream === "inbox") pages.onInboxReset();
    else {
      pages.clear();
      pages.refresh();
    }
    fake.release();
    await flush();
    expect(pages.items).toBeNull();
    expect(told).toEqual([]);
    fake.setHold(false);
    fake.release();
    await expect.poll(() => told.length).toBe(1);
    expect(pages.items?.map((c) => c.id)).toEqual(["itm_3"]);
    pages.dispose();
  });

  it("a read that started before an item_deleted cannot bring the deleted row back", async () => {
    let list = [card(1, 10), card(2, 20)];
    const fake = pagedRpc(() => list);
    const told: boolean[] = [];
    const pages = new WaitingPages(fake.rpc, "me", (ok) => told.push(ok));
    fake.setHold(true);
    pages.refresh();
    await flush();
    // Delete arrives while the first read (which already captured both cards) is still in flight.
    list = [card(1, 10)];
    pages.noteDeleted("itm_2");
    pages.refresh();
    expect(pages.isDeleted("itm_2")).toBe(true);
    // Release the pre-delete read: it must not republish itm_2.
    fake.release();
    await expect.poll(() => told.length).toBe(1);
    expect(pages.items?.map((c) => c.id)).toEqual(["itm_1"]);
    expect(pages.isDeleted("itm_2")).toBe(true);
    // Release the post-delete read: list stays without itm_2 and the tombstone retires.
    fake.setHold(false);
    fake.release();
    await expect.poll(() => told.length).toBe(2);
    expect(pages.items?.map((c) => c.id)).toEqual(["itm_1"]);
    expect(pages.isDeleted("itm_2")).toBe(false);
    pages.dispose();
  });
});

describe("rows", () => {
  it("the address card adds a row only when the list lacks its item, or holds an older card of it", () => {
    const listed = [card(1, 10), card(2, 20)];
    expect(ids(rowsOf(listed, null))).toEqual(["itm_2", "itm_1"]);
    expect(ids(rowsOf(listed, card(9, 30)))).toEqual(["itm_9", "itm_2", "itm_1"]);
    // An older address card does not replace the listed one; a newer one does.
    expect(rowsOf(listed, card(1, 5, 0)).find((r) => r.card.id === "itm_1")?.card.waiting_since).toBe(10);
    expect(rowsOf(listed, card(1, 40, 2)).find((r) => r.card.id === "itm_1")?.card.waiting_since).toBe(40);
  });
});

describe("the selection when its row leaves", () => {
  it("the next row takes it, else the one above, else none", () => {
    expect(nextAfter(["a", "b", "c"], "b", ["a", "c"])).toBe("c");
    expect(nextAfter(["selected", "filtered-out", "visible"], "selected", ["visible"])).toBe("visible");
    expect(nextAfter(["a", "b", "c"], "c", ["a", "b"])).toBe("b");
    expect(nextAfter(["a", "b", "c"], "b", ["a"])).toBe("a");
    expect(nextAfter(["a"], "a", [])).toBeNull();
    // A row that was never listed moves nothing.
    expect(nextAfter(["a", "b"], "z", ["a"])).toBeNull();
  });
});

describe("boards the view drops", () => {
  it("drops a board no row and not the pane use, and releases its entry's cleanups", () => {
    const listed = [{ card: { ...card(1), board_id: "brd_rows" } as ItemCard }];
    expect(boardsToDrop(["brd_rows", "brd_pane", "brd_old"], listed, "brd_pane")).toEqual(["brd_old"]);
    const entries = new Entries<{ id: string }>(null);
    let released = 0;
    entries.open("brd_old", () => {
      onCleanup(() => released++);
      return { id: "brd_old" };
    });
    expect(entries.size).toBe(1);
    entries.drop("brd_old");
    expect([entries.size, entries.get("brd_old"), released]).toEqual([0, undefined, 1]);
    // Opened again, it is a new entry with its own cleanups.
    entries.open("brd_old", () => ({ id: "brd_old" }));
    entries.dropAll();
    expect(entries.size).toBe(0);
  });
});
