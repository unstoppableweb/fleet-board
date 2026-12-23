import { describe, expect, it } from "vitest";
import type { EventEnvelope, ItemCard } from "../api/types";
import { createWaitingState, reduceWaiting, type WaitingInput } from "./waitingReducer";

const id = "itm_a";
const self = "agt_viewer";
const other = "agt_asker";
const card = (version: number, wait_id?: string): ItemCard => ({
  id, version, wait_id, board_id: "brd_a", number: 1, title: "Confirm the window",
  waiting_on: wait_id === undefined ? undefined : { id: self, name: "viewer" },
} as ItemCard);
const active = card(2, "wait_a");
const absent = card(4);
const clear = (actor = other, version = 4, cursor = "clear", wait = "wait_a", comment?: string): EventEnvelope => ({
  actor, cursor, item: id, kind: "item_updated", seq: version,
  data: { item: card(version), changes: [{ field: "waiting_on", from: { wait_id: wait }, to: null, comment }] },
} as EventEnvelope);

function harness() {
  let state = createWaitingState(self);
  const send = (input: WaitingInput) => {
    const result = reduceWaiting(state, input);
    state = result.state;
    return result.effects;
  };
  return { send, state: () => state, row: () => state.rows.get(id), latest: () => state.latest.get(id) };
}

describe("waiting rows by item version", () => {
  it("keeps my row when an older sibling changes and ignores stale clears", () => {
    const { send, row, state } = harness();
    const mine = { wait_id: "wait_a", agent: active.waiting_on!, since: 12, question_preview: "Mine?", question_count: 2 };
    const sibling = { ...mine, agent: { id: other, name: "other" }, since: 1, wait_id: "other" };
    const both = { ...active, wait_id: sibling.wait_id, waiting_on: sibling.agent, waits: [sibling, mine] };
    send({ kind: "feed", cards: [both] });
    expect(row()?.card).toMatchObject({ wait_id: "wait_a", waiting_since: 12, waiting_question: "Mine?", question_count: 2 });
    expect(send({ kind: "event", cards: [{ ...both, version: 6, waits: [{ ...sibling, wait_id: "another" }, mine] }, absent] })).toEqual([]);
    expect(row()?.card.wait_id).toBe("wait_a");
    expect(state().own).toBeUndefined();
  });

  it.each(["feed", "address", "event"] as const)("takes an active %s card while Refresh is pending", (source) => {
    const { send, row } = harness();
    send({ kind: "feed", cards: [active] });
    const [check] = send({ kind: "event", cards: [absent] });
    send({ kind: "refresh", after: 2 });
    send({ kind: source, cards: [card(5, "wait_a")] });
    send({ kind: "history", check: check!, events: [clear()] });
    expect(row()?.card.version).toBe(5);
    expect(row()?.mark).toBeUndefined();
  });

  it.each(["before", "after"])("keeps the clearing version when a pre-clear card arrives %s proof", (when) => {
    const { send, row, latest } = harness();
    send({ kind: "feed", cards: [active] });
    const [check] = send({ kind: "feed", cards: [] });
    const delay = { kind: "event", cards: [card(3, "wait_a")] } as const;
    if (when === "before") send(delay);
    send({ kind: "history", check: check!, events: [clear()] });
    if (when === "after") send(delay);
    expect(row()?.mark).toEqual({ label: "Cleared", version: 4, wait: "wait_a" });
    expect(latest()?.version).toBe(4);
  });

  it.each(["not_found", "forbidden", "deleted"] as const)("drops a retained row on %s", (reason) => {
    const { send, row } = harness();
    send({ kind: "feed", cards: [active] });
    const [check] = send({ kind: "event", cards: [absent] });
    send({ kind: "history", check: check!, events: [clear()] });
    expect(row()?.mark?.label).toBe("Cleared");
    send({ kind: "drop", id, reason });
    send({ kind: "page", cards: [active], read: 2 });
    send({ kind: "history", check: check!, events: [clear()] });
    expect(row()).toBeUndefined();
  });

  it("discards an old address card and proof on a qualifying Refresh", () => {
    const { send, row } = harness();
    send({ kind: "address", cards: [active] });
    const [check] = send({ kind: "event", cards: [absent] });
    send({ kind: "history", check: check!, events: [clear(self)] });
    send({ kind: "refresh", after: 2 });
    send({ kind: "page", cards: [], read: 2 });
    expect(row()?.mark?.label).toBe("Answered");
    expect(send({ kind: "page", cards: [], read: 3 })).toEqual([]);
    expect(send({ kind: "address", cards: [absent] })).toEqual([]);
    send({ kind: "history", check: check!, events: [clear(self)] });
    expect(row()).toBeUndefined();
  });

  it("shows the reactivated feed card even when pages fail", () => {
    const { send, row } = harness();
    send({ kind: "page", cards: [active], read: 1 });
    const [check] = send({ kind: "page", cards: [], read: 2 });
    send({ kind: "history", check: check!, events: [clear()] });
    send({ kind: "feed", cards: [card(5, "wait_a")] });
    // A failed reread has no snapshot to publish.
    expect(row()?.card.version).toBe(5);
    expect(row()?.mark).toBeUndefined();
  });

  it.each([{ events: undefined }, { events: [] }, { events: [clear(other, 4, "clear", "different")] }])("removes the candidate without exact history (%j)", ({ events }) => {
    const { send, row } = harness();
    send({ kind: "feed", cards: [active] });
    const [check] = send({ kind: "feed", cards: [] });
    send({ kind: "history", check: check!, events });
    expect(row()).toBeUndefined();
  });

  it("keeps a wait listed again at the same version after an omission", () => {
    const { send, row } = harness();
    send({ kind: "feed", cards: [active] });
    const [omitted] = send({ kind: "feed", cards: [] });
    send({ kind: "page", cards: [active], read: 1 });
    send({ kind: "history", check: omitted!, events: [] });
    expect(row()).toEqual({ card: active });

    const [stillOmitted] = send({ kind: "page", cards: [], read: 2 });
    send({ kind: "history", check: stillOmitted!, events: [] });
    expect(row()).toBeUndefined();
  });

  it("keeps a feed mark when the first pages arrive", () => {
    const { send, row } = harness();
    send({ kind: "feed", cards: [active] });
    const [check] = send({ kind: "feed", cards: [] });
    send({ kind: "page", cards: [], read: 1 });
    send({ kind: "history", check: check!, events: [clear()] });
    expect(row()?.mark?.label).toBe("Cleared");
  });

  it("keeps the mark until the reset reread and lets the new store use lower versions", () => {
    const { send, row } = harness();
    send({ kind: "feed", cards: [active] });
    const [check] = send({ kind: "event", cards: [absent] });
    send({ kind: "history", check: check!, events: [clear()] });
    send({ kind: "refresh", after: 2, reset: true });
    send({ kind: "page", cards: [active], read: 2 });
    expect(row()?.mark?.label).toBe("Cleared");
    send({ kind: "page", cards: [card(1, "wait_b")], read: 3 });
    send({ kind: "history", check: check!, events: [clear()] });
    expect(row()?.card.wait_id).toBe("wait_b");
    expect(row()?.mark).toBeUndefined();
  });

  it.each([false, true])("keeps a write across a same-wait edit and proves only its own clear (%s)", (matches) => {
    const { send, state } = harness();
    send({ kind: "feed", cards: [active] });
    const write = { card: active, key: "current pane" };
    send({ kind: "write", write });
    send({ kind: "event", cards: [card(3, "wait_a")] });
    expect(state().own?.write).toBe(write);
    const [check] = send({ kind: "written", write, cursor: matches ? "clear" : "another" });
    send({ kind: "history", check: check!, events: [clear(self)] });
    expect(state().own?.end?.cursor).toBe(matches ? "clear" : undefined);
  });

  it("proves the clear only when reactivation precedes or matches the submitted version", () => {
    for (const reactivationVersion of [4, 5]) {
      const { send, state } = harness();
      send({ kind: "feed", cards: [active] });
      const write = { card: active, key: "current pane", if_version: 4 };
      send({ kind: "write", write });
      const [check] = send({ kind: "written", write, cursor: "clear" });
      const reactivation = {
        ...clear(other, reactivationVersion, "reactivation"),
        data: { item: card(reactivationVersion, "wait_a"), changes: [{ field: "waiting_on", from: null, to: { wait_id: "wait_a" } }] },
      };
      send({ kind: "history", check: check!, events: [clear(self, reactivationVersion + 1), reactivation] });
      expect(state().own?.end?.cursor).toBe(reactivationVersion === 4 ? "clear" : undefined);
    }
  });

  it("retains the row for exact own-write history after its row check fails", () => {
    const { send, row, state } = harness();
    send({ kind: "feed", cards: [active] });
    const write = { card: active, key: "current pane" };
    send({ kind: "write", write });
    const [rowCheck, ownCheck] = send({ kind: "written", write, cursor: "clear", item: absent });
    send({ kind: "history", check: rowCheck! });
    expect(row()?.card).toBe(active);
    send({ kind: "history", check: ownCheck!, events: [clear(self)] });
    expect(row()?.mark).toEqual({ label: "Answered", version: 4, wait: "wait_a" });
    expect(state().own?.end?.cursor).toBe("clear");
  });

  it("marks an address row when the viewer's comment proves the clear before other sources", () => {
    const { send, row, state, latest } = harness();
    send({ kind: "page", cards: [], read: 1 });
    send({ kind: "address", cards: [active] });
    const write = { card: active, key: "current pane" };
    send({ kind: "write", write });
    const [check] = send({ kind: "written", write, cursor: "comment", comment: { id: "cmt_a" } });
    send({ kind: "history", check: check!, events: [clear(self, 4, "clear", "wait_a", "cmt_a")] });
    send({ kind: "page", cards: [], read: 2 });
    expect(state().own?.end?.cursor).toBe("clear");
    expect(row()?.mark).toEqual({ label: "Answered", version: 4, wait: "wait_a" });
    expect(latest()?.version).toBe(4);
  });
});
