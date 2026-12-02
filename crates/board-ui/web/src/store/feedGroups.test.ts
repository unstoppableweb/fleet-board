// The shared collapsed-activity fixtures: the web feed's grouping
// must give the rows the CLI's compact history gives (`compact.rs` reads the
// same file), and the net view what each case expects.
import { createRoot, createSignal } from "solid-js";
import { describe, expect, it } from "vitest";
import type { Comment, EventEnvelope } from "../api/types";
import type { FeedEntry } from "./feed";
import { groupFeed, netRows, stableRows, type FeedGroup, type FeedRow, type GroupSlot, type NetRow as NetRowObject } from "./feedGroups";
import fixtures from "../../../../board/tests/fixtures/activity-groups.json?raw";

type Row = { kind: "event"; seq: number } | { kind: "group"; seqs: number[]; fields: string[]; summary: string };
type NetRow = { kind: "event"; seq: number } | { kind: "noop"; field: string; seqs: number[] };
interface Case {
  name: string;
  events: EventEnvelope[];
  rows: Row[];
  net?: Record<string, NetRow[]>;
}

const cases = (JSON.parse(fixtures) as { cases: Case[] }).cases;

const entryOf = (event: EventEnvelope): FeedEntry =>
  event.kind === "comment_added"
    ? { type: "comment", key: `c:${event.seq}`, at: event.at, seq: event.seq, comment: (event.data as { comment: Comment }).comment, event }
    : { type: "event", key: `e:${event.seq}`, at: event.at, seq: event.seq, event };
const rowOf = (row: FeedRow): Row => (row.type === "group" ? { kind: "group", seqs: row.entries.map((e) => e.seq), fields: [...row.fields], summary: row.summary } : { kind: "event", seq: row.seq });

describe("collapsed activity: the shared fixtures", () => {
  for (const c of cases) {
    it(c.name, () => {
      const rows = groupFeed(c.events.map(entryOf));
      expect(rows.map(rowOf)).toEqual(c.rows);
      for (const [first, want] of Object.entries(c.net ?? {})) {
        const group = rows.find((row): row is FeedGroup => row.type === "group" && row.entries[0]?.seq === Number(first));
        expect(group, `the group at ${first}`).toBeDefined();
        const net = netRows(group as FeedGroup).map((row): NetRow => (row.type === "noop" ? { kind: "noop", field: row.field, seqs: row.entries.map((e) => e.seq) } : { kind: "event", seq: row.entry.seq }));
        expect(net).toEqual(want);
      }
    });
  }

  it("keeps a group's key and object while nothing in it changes, and its key when a live event joins it", () => {
    const events = cases[1]?.events ?? [];
    const cache = new Map<string, FeedGroup>();
    const entries = events.map(entryOf);
    const first = groupFeed(entries, cache);
    expect(groupFeed(entries, cache)).toEqual(first);
    const last = first[first.length - 1] as FeedGroup;
    expect(groupFeed(entries, cache)[first.length - 1]).toBe(last);
    const live = entryOf({ ...(events[events.length - 1] as EventEnvelope), seq: 99, at: 99_000, cursor: "dbs_x.99.t" });
    const grown = groupFeed([...entries, live], cache)[first.length - 1] as FeedGroup;
    expect(grown.key).toBe(last.key);
    expect(grown.entries.map((e) => e.seq)).toEqual([14, 15, 99]);
  });

  it("keeps the net view's row objects while a live event joins the open group", () => {
    const events = cases.find((c) => c.name.startsWith("net: one actor's A to B to A"))?.events ?? [];
    const entries = events.map(entryOf);
    const net = new Map<string, NetRowObject>();
    const first = groupFeed(entries).find((row): row is FeedGroup => row.type === "group") as FeedGroup;
    const before = netRows(first, net);
    const live = entryOf({ ...(events[2] as EventEnvelope), seq: 9, at: 6 * 60_000, cursor: "dbs_x.9.t" });
    const grown = groupFeed([...entries.slice(0, 4), live]).find((row): row is FeedGroup => row.type === "group") as FeedGroup;
    const after = netRows(grown, net);
    expect(after.length).toBe(before.length + 1);
    for (const row of before) expect(after).toContain(row);
  });

  it("keeps a group's slot when a newer status change makes the old latest one (and the row before it) join it", () => {
    const events = cases.find((c) => c.name.startsWith("events that stay visible split runs"))?.events ?? [];
    const entries = events.map(entryOf);
    // 12 is the latest status change (a row); 13 and 14 make a group after it, and 11 is a row before it.
    const newer = entryOf({ ...(events[11] as EventEnvelope), seq: 15, at: 15_000, cursor: "dbs_x.15.t" });
    createRoot((dispose) => {
      const [feed, setFeed] = createSignal(entries);
      const rows = stableRows(() => groupFeed(feed()));
      const slotWith = (seq: number): GroupSlot | undefined =>
        rows().find((row): row is GroupSlot => row.type === "slot" && row.group().entries.some((entry) => entry.seq === seq));
      const before = slotWith(13);
      expect(before?.group().entries.map((e) => e.seq)).toEqual([13, 14]);
      setFeed([...entries, newer]);
      const after = slotWith(13);
      expect(after?.group().entries.map((e) => e.seq)).toEqual([11, 12, 13, 14]);
      expect(after).toBe(before);
      dispose();
    });
  });

  const envelope = (seq: number, kind: string, data: Record<string, unknown>): EventEnvelope => ({ cursor: `dbs_x.${seq}.t`, seq, at: seq * 1000, actor: "agt_a", actor_name: "alice", kind, data });
  const priority = (seq: number): EventEnvelope => envelope(seq, "item_updated", { changes: [{ field: "priority", from: "low", to: "high" }] });
  const move = (seq: number): EventEnvelope => envelope(seq, "item_moved", { from_status: "sts_a", changes: [{ field: "status", from: { id: "sts_a" }, to: { id: "sts_b" } }] });

  it("keeps the open group's slot when two groups merge", () => {
    // G[2,3], the latest status change 4 (a row), G[5,6]; a newer status change 7 merges them.
    const events = [envelope(1, "comment_added", { comment: { id: "cmt_1" } }), priority(2), priority(3), move(4), priority(5), priority(6)];
    createRoot((dispose) => {
      const [feed, setFeed] = createSignal(events.map(entryOf));
      const rows = stableRows(() => groupFeed(feed()));
      const slots = (): GroupSlot[] => rows().filter((row): row is GroupSlot => row.type === "slot");
      expect(slots().map((slot) => slot.group().entries.map((e) => e.seq))).toEqual([[2, 3], [5, 6]]);
      const later = slots()[1] as GroupSlot;
      later.setOpen(true);
      setFeed([...events, move(7)].map(entryOf));
      expect(slots().map((slot) => slot.group().entries.map((e) => e.seq))).toEqual([[2, 3, 4, 5, 6]]);
      expect(slots()[0]).toBe(later);
      expect(later.open()).toBe(true);
      dispose();
    });
  });

  it("keeps a pinned entry a row, splitting its run", () => {
    const entries = [priority(1), priority(2), priority(3)].map(entryOf);
    const rows = groupFeed(entries, undefined, new Set([(entries[1] as FeedEntry).key]));
    expect(rows.map(rowOf)).toEqual([{ kind: "event", seq: 1 }, { kind: "event", seq: 2 }, { kind: "event", seq: 3 }]);
  });

  it("keeps the slot of the open group the viewer is using when two open groups merge", () => {
    const events = [envelope(1, "comment_added", { comment: { id: "cmt_1" } }), priority(2), priority(3), move(4), priority(5), priority(6)];
    createRoot((dispose) => {
      const [feed, setFeed] = createSignal(events.map(entryOf));
      const using = new Set([`e:6`]);
      const rows = stableRows(() => groupFeed(feed()), () => using);
      const slots = (): GroupSlot[] => rows().filter((row): row is GroupSlot => row.type === "slot");
      const [earlier, later] = slots() as [GroupSlot, GroupSlot];
      earlier.setOpen(true);
      later.setOpen(true);
      setFeed([...events, move(7)].map(entryOf));
      expect(slots()).toEqual([later]);
      dispose();
    });
  });
});

