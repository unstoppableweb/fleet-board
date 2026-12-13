import { describe, expect, it } from "vitest";
import type { Comment, EventEnvelope } from "../api/types";
import { historyProgress, mergeFeed, type FeedCache } from "./feed";

const author = { id: "agt_a", name: "alice" };

function comment(id: string, at: number, body = id): Comment {
  return { id, item_id: "tsk_1", author, body, kind: "comment", created_at: at };
}

function event(seq: number, at: number, kind = "item_moved", data: Record<string, unknown> = {}): EventEnvelope {
  return { cursor: `dbs_a.${seq}.t`, seq, at, actor: author.id, actor_name: author.name, item: "tsk_1", kind, data };
}

function commented(seq: number, c: Comment): EventEnvelope {
  return event(seq, c.created_at, "comment_added", { comment: c, comment_count: 1 });
}

const keys = (entries: ReturnType<typeof mergeFeed>): string[] => entries.map((e) => e.key);

describe("mergeFeed", () => {
  it("interleaves history entries and comments by time", () => {
    const c1 = comment("cmt_1", 150);
    const c2 = comment("cmt_2", 350);
    const history = [event(1, 100, "item_created"), commented(2, c1), event(3, 300), commented(4, c2), event(5, 400)];
    expect(keys(mergeFeed(history, [c1, c2], "complete"))).toEqual(["e:1", "c:cmt_1", "e:3", "c:cmt_2", "e:5"]);
  });

  it("takes comments from their comment_added entries, deduplicated by id with the comment list", () => {
    const c1 = comment("cmt_1", 150, "from the list");
    const fromEvent = comment("cmt_1", 150, "from the event");
    const feed = mergeFeed([event(1, 100, "item_created"), commented(2, fromEvent)], [c1], "complete");
    expect(keys(feed)).toEqual(["e:1", "c:cmt_1"]);
    const entry = feed[1];
    expect(entry?.type === "comment" && entry.comment.body).toBe("from the event");
    expect(entry?.type === "comment" && entry.event?.seq).toBe(2);
  });

  it("orders equal timestamps by seq, a comment without an event after the events at or before its time", () => {
    const c1 = comment("cmt_1", 200);
    const pending = comment("cmt_9", 200);
    const history = [event(7, 200), commented(5, c1), event(6, 200)];
    expect(keys(mergeFeed(history, [c1, pending], "complete"))).toEqual(["c:cmt_1", "e:6", "e:7", "c:cmt_9"]);
  });

  it("orders sequenced entries by seq even when their time decreases (concurrent writes)", () => {
    // The store reads the clock before it serializes writes: seq 3 may carry an earlier `at` than seq 2.
    const c1 = comment("cmt_1", 300);
    const c2 = comment("cmt_2", 250);
    const history = [event(1, 100, "item_created"), commented(2, c1), commented(3, c2), event(4, 240)];
    expect(keys(mergeFeed(history, [c1, c2], "complete"))).toEqual(["e:1", "c:cmt_1", "c:cmt_2", "e:4"]);
    // The history list's order does not matter either: seq decides.
    expect(keys(mergeFeed([event(4, 240), commented(3, c2), event(1, 100, "item_created"), commented(2, c1)], [], "complete"))).toEqual(["e:1", "c:cmt_1", "c:cmt_2", "e:4"]);
  });

  it("places a comment without a seq after the last sequenced entry at or before its time, never reordering them", () => {
    const history = [event(1, 100, "item_created"), event(2, 300), event(3, 200), event(4, 400)];
    // At 250: after seq 3 (the last sequenced entry with at <= 250), not between seq 1 and seq 2.
    expect(keys(mergeFeed(history, [comment("cmt_a", 250)], "complete"))).toEqual(["e:1", "e:2", "e:3", "c:cmt_a", "e:4"]);
    // Earlier than everything: first; later than everything: last.
    expect(keys(mergeFeed(history, [comment("cmt_b", 50), comment("cmt_c", 900)], "complete"))).toEqual(["c:cmt_b", "e:1", "e:2", "e:3", "e:4", "c:cmt_c"]);
    // Several in one place: by (created_at, id).
    expect(keys(mergeFeed(history, [comment("cmt_z", 260), comment("cmt_y", 260), comment("cmt_x", 255)], "complete"))).toEqual(["e:1", "e:2", "e:3", "c:cmt_x", "c:cmt_y", "c:cmt_z", "e:4"]);
  });

  it("shows the own comment from add_comment's answer, replaced by its event under the same key", () => {
    const own = comment("cmt_own", 500, "mine");
    const before = mergeFeed([event(1, 100, "item_created")], [own], "complete");
    expect(keys(before)).toEqual(["e:1", "c:cmt_own"]);
    expect(before[1]?.type === "comment" && before[1].event).toBeUndefined();
    const after = mergeFeed([event(1, 100, "item_created"), commented(2, { ...own })], [own], "complete");
    expect(keys(after)).toEqual(["e:1", "c:cmt_own"]);
    expect(after[1]?.type === "comment" && after[1].event?.seq).toBe(2);
  });

  it("holds back list comments older than the oldest loaded event while history is still paging", () => {
    const old = comment("cmt_old", 150);
    const inside = comment("cmt_in", 250);
    const own = comment("cmt_own", 900);
    // Non-monotonic timestamps: seq 3 has the minimum `at` (200), seq 2 has 300.
    const history = [event(2, 300), event(3, 200)];
    expect(keys(mergeFeed(history, [old, inside, own], "partial"))).toEqual(["e:2", "e:3", "c:cmt_in", "c:cmt_own"]);
    expect(keys(mergeFeed(history, [old, inside, own], "complete"))).toEqual(["c:cmt_old", "e:2", "e:3", "c:cmt_in", "c:cmt_own"]);
    // No history page in yet (or it failed): the comments show on their own.
    expect(keys(mergeFeed([], [old, inside, own], "none"))).toEqual(["c:cmt_old", "c:cmt_in", "c:cmt_own"]);
  });

  it("leaves out counters and renders legacy events and undecodable comment events as history entries", () => {
    const history = [event(1, 100, "item_created"), event(2, 110, "item_counters"), event(3, 120, "item_updated", { fields: ["labels"] }), event(4, 130, "comment_added", { comment: { id: 5 } })];
    const feed = mergeFeed(history, [], "complete");
    expect(keys(feed)).toEqual(["e:1", "e:3", "e:4"]);
    expect(feed.map((e) => e.type)).toEqual(["event", "event", "event"]);
  });

  it("is empty after a reload empties both lists", () => {
    const c1 = comment("cmt_1", 150);
    const cache: FeedCache = new Map();
    expect(mergeFeed([event(1, 100), commented(2, c1)], [c1], "complete", cache)).toHaveLength(2);
    expect(mergeFeed([], [], "none", cache)).toEqual([]);
    expect(cache.size).toBe(0);
  });

  it("keeps an unchanged entry's object across merges (rows are not rebuilt)", () => {
    const cache: FeedCache = new Map();
    const created = event(1, 100, "item_created");
    const c1 = comment("cmt_1", 150);
    const first = mergeFeed([created], [c1], "complete", cache);
    const second = mergeFeed([created, event(2, 200)], [c1], "complete", cache);
    expect(second[0]).toBe(first[0]);
    expect(second[1]).toBe(first[1]);
    // The optimistic comment becomes its event: a new entry under the same key.
    // (Its event is seq 3, so it now follows seq 2 although its time is earlier.)
    const third = mergeFeed([created, commented(3, c1), event(2, 200)], [c1], "complete", cache);
    expect(keys(third)).toEqual(["e:1", "e:2", "c:cmt_1"]);
    expect(third[0]).toBe(first[0]);
    expect(third[2]).not.toBe(first[1]);
  });

  it("reads the history list's progress", () => {
    expect(historyProgress({ loaded: false, complete: false })).toBe("none");
    expect(historyProgress({ loaded: true, complete: false })).toBe("partial");
    expect(historyProgress({ loaded: true, complete: true })).toBe("complete");
  });
});

describe("mergeFeed and subscriber echoes", () => {
  it("leaves out an item_updated that only echoes a subscribers_changed", () => {
    const added = [{ id: "agt_x", name: "x" }];
    const history = [
      event(1, 100, "item_created"),
      event(2, 200, "subscribers_changed", { added, removed: [] }),
      event(3, 200, "item_updated", { fields: ["subscribers"], changes: [{ field: "subscribers", added, removed: [] }] }),
    ];
    expect(keys(mergeFeed(history, [], "complete"))).toEqual(["e:1", "e:2"]);
  });
});
