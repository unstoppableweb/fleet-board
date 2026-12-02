import { describe, expect, it } from "vitest";
import type { EventEnvelope, StatusCategory } from "./api/types";
import { describedText, describeEvent, isSubscriberEcho, readChange, readChanges, readReason, type Part } from "./history";
import { buildMarkdown, MARKDOWN_TAGS, type MdDocument, type MdElement } from "./markdownDom";

const statuses: Record<string, { name: string; category: StatusCategory }> = {
  sts_todo: { name: "Todo", category: "queued" },
  sts_doing: { name: "In Progress", category: "active" },
  sts_review: { name: "In Review", category: "review" },
};
const ctx = { status: (id: string) => statuses[id] };

const actor = { id: "agt_b", name: "builder" };
const other = { id: "agt_x", name: "xavier" };

function event(kind: string, data: Record<string, unknown>, patch: Partial<EventEnvelope> = {}): EventEnvelope {
  return { cursor: "dbs_a.10.t", seq: 10, at: 1000, actor: actor.id, actor_name: actor.name, board: "brd_b", item: "tsk_1", kind, data, ...patch };
}

function card(patch: Record<string, unknown> = {}): Record<string, unknown> {
  return { id: "tsk_1", kind: "task", number: 4, title: "Task", status_id: "sts_doing", version: 3, ...patch };
}

const text = (kind: string, data: Record<string, unknown>, patch: Partial<EventEnvelope> = {}): string[] => describedText(describeEvent(event(kind, data, patch), ctx));

describe("readChange", () => {
  it("reads every field family with its display snapshots", () => {
    expect(readChange({ field: "status", from: { id: "sts_a", name: "Todo", category: "queued" }, to: { id: "sts_b", name: "Done", category: "done" } })).toEqual({
      field: "status",
      from: { id: "sts_a", name: "Todo", category: "queued" },
      to: { id: "sts_b", name: "Done", category: "done" },
    });
    expect(readChange({ field: "priority", from: "low", to: "urgent" })).toEqual({ field: "priority", from: "low", to: "urgent" });
    expect(readChange({ field: "title", from: "A", to: "B" })).toEqual({ field: "title", from: "A", to: "B" });
    expect(readChange({ field: "project_id", to: { id: "prj_1", number: 2, title: "Alpha" } })).toEqual({ field: "project_id", to: { id: "prj_1", number: 2, title: "Alpha" } });
    expect(readChange({ field: "description", revision: 3 })).toEqual({ field: "description", revision: 3 });
    expect(readChange({ field: "labels", added: [{ id: "lbl_1", name: "Bug", color: "#f00" }], removed: [{ id: "lbl_2", name: "Feature" }] })).toEqual({
      field: "labels",
      added: [{ id: "lbl_1", name: "Bug", color: "#f00" }],
      removed: [{ id: "lbl_2", name: "Feature" }],
    });
    expect(readChange({ field: "links", added: ["pr=https://x/1", { kind: "url", target: "https://y" }] })).toEqual({
      field: "links",
      added: ["pr=https://x/1", { kind: "url", target: "https://y" }],
      removed: [],
    });
  });

  it("skips malformed entries and unknown fields without throwing", () => {
    expect(readChange(null)).toBeUndefined();
    expect(readChange("status")).toBeUndefined();
    expect(readChange({ field: "waiting_on", from: 1 })).toBeUndefined();
    expect(readChange({ field: "description" })).toBeUndefined();
    // A malformed snapshot side is dropped; an unknown category reads as unknown.
    expect(readChange({ field: "status", from: { id: 1 }, to: { id: "sts_b", name: "New", category: "weird" } })).toEqual({ field: "status", to: { id: "sts_b", name: "New", category: "unknown" } });
    // Malformed set members are skipped.
    expect(readChange({ field: "labels", added: [{ id: "lbl_1" }, { id: "lbl_2", name: "Ok" }] })).toEqual({ field: "labels", added: [{ id: "lbl_2", name: "Ok" }], removed: [] });
    expect(readChanges({ changes: [{ field: "title", from: "a", to: "b" }, { field: "nope" }, 7] })).toEqual([{ field: "title", from: "a", to: "b" }]);
    expect(readChanges({ fields: ["labels"] })).toBeUndefined();
  });

  it("decodes hand-off reasons, unknown values as unknown", () => {
    expect(readReason({ reason: "stolen" })).toBe("stolen");
    expect(readReason({ reason: "agent_disabled" })).toBe("agent_disabled");
    expect(readReason({ reason: "teleported" })).toBe("unknown");
    expect(readReason({})).toBeUndefined();
  });
});

describe("describeEvent with changes", () => {
  it("renders scalar changes with their values", () => {
    expect(
      text("item_updated", {
        item: card(),
        fields: ["priority", "title"],
        changes: [
          { field: "priority", from: "low", to: "high" },
          { field: "title", from: "Old name", to: "New name" },
        ],
      }),
    ).toEqual(["priority Low → High", "renamed from Old name to New name"]);
  });

  it("renders label, PR and link sets with + and −; a subscriber set is left to its own event", () => {
    expect(
      text("item_updated", {
        item: card(),
        fields: ["labels", "pull_requests", "links", "subscribers"],
        changes: [
          { field: "labels", added: [{ id: "lbl_1", name: "Bug", color: "#d64545" }], removed: [{ id: "lbl_2", name: "Feature" }] },
          { field: "pull_requests", added: ["acme/api#12"], removed: ["acme/api#3"] },
          { field: "links", added: ["branch=feat/x"], removed: [{ kind: "url", target: "https://old" }] },
          { field: "subscribers", added: [other], removed: [] },
        ],
      }),
      // Subscribers render from their own `subscribers_changed` event, not here.
    ).toEqual(["labels +Bug −Feature", "pull requests +acme/api#12 −acme/api#3", "links +branch=feat/x −url=https://old"]);
  });

  it("keeps label snapshots: a label renamed or deleted since still shows its name then", () => {
    const described = describeEvent(event("item_updated", { item: card(), changes: [{ field: "labels", added: [{ id: "lbl_gone", name: "Old label", color: "#123456" }] }] }), ctx);
    expect(described.rows[0]).toEqual([
      { t: "text", text: "labels" },
      { t: "label", name: "Old label", color: "#123456", sign: "+" },
    ]);
  });

  it("renders project and parent moves with their snapshots", () => {
    const alpha = { id: "prj_1", number: 1, title: "Alpha" };
    const beta = { id: "prj_2", number: 2, title: "Beta" };
    expect(text("item_updated", { item: card(), changes: [{ field: "project_id", from: alpha, to: beta }] })).toEqual(["moved from project #1 Alpha to #2 Beta"]);
    expect(text("item_updated", { item: card(), changes: [{ field: "project_id", to: beta }] })).toEqual(["added to project #2 Beta"]);
    expect(text("item_updated", { item: card(), changes: [{ field: "project_id", from: alpha }] })).toEqual(["removed from project #1 Alpha"]);
    expect(text("item_updated", { item: card(), changes: [{ field: "parent_id", to: { id: "tsk_9", number: 9, title: "Epic" } }] })).toEqual(["set parent #9 Epic"]);
  });

  it("renders a description edit as a revision to open", () => {
    const described = describeEvent(event("item_updated", { item: card(), fields: ["description"], changes: [{ field: "description", revision: 3 }] }), ctx);
    expect(describedText(described)).toEqual(["description edited (revision 3)"]);
    expect(described.rows[0]?.[1]).toEqual({ t: "revision", revision: 3 });
  });

  it("renders a status move from the recorded snapshots, not the current names", () => {
    const rows = describeEvent(
      event("item_moved", {
        item: card({ status_id: "sts_review" }),
        from_status: "sts_doing",
        reason: "move",
        message: "PR up",
        changes: [{ field: "status", from: { id: "sts_doing", name: "Doing (old name)", category: "active" }, to: { id: "sts_review", name: "Review", category: "review" } }],
      }),
      ctx,
    );
    expect(describedText(rows)).toEqual(["moved it Doing (old name) → Review"]);
    expect(rows.message).toBe("PR up");
    const chips = (rows.rows[0] ?? []).filter((p): p is Extract<Part, { t: "status" }> => p.t === "status");
    expect(chips.map((c) => c.category)).toEqual(["active", "review"]);
  });

  it("renders hand-offs: owner A → B with the reason", () => {
    expect(text("owner_changed", { item: card({ owner: other }), previous_owner: actor, reason: "assigned" })).toEqual(["owner @builder → @xavier (assigned)"]);
    expect(text("owner_changed", { item: card(), previous_owner: other, reason: "released" })).toEqual(["owner @xavier → none (released)"]);
    // A steal names both sides.
    expect(
      text("item_claimed", { item: card({ owner: actor, status_id: "sts_doing" }), from_status: "sts_doing", previous_owner: other, reason: "stolen" }),
    ).toEqual(["claimed it", "owner @xavier → @builder (stolen)"]);
    expect(text("item_released", { item: card({ status_id: "sts_todo" }), from_status: "sts_doing", previous_owner: other, reason: "agent_disabled" }, { actor: null, actor_name: "" })).toEqual([
      "released it In Progress → Todo",
      "owner @xavier → none (agent disabled)",
    ]);
    // A plain claim by its new owner does not repeat itself.
    expect(text("item_claimed", { item: card({ owner: actor, status_id: "sts_doing" }), from_status: "sts_todo", reason: "claimed" })).toEqual(["claimed it Todo → In Progress"]);
  });

  it("an unknown reason renders no reason", () => {
    expect(text("owner_changed", { item: card({ owner: other }), previous_owner: actor, reason: "teleported" })).toEqual(["owner @builder → @xavier"]);
  });

  it("renders initial values of a created item after its status", () => {
    expect(
      text("item_created", { item: card({ status_id: "sts_todo" }), changes: [{ field: "status", to: { id: "sts_todo", name: "Todo", category: "queued" } }, { field: "labels", added: [{ id: "lbl_1", name: "Bug" }] }] }),
    ).toEqual(["created it in Todo", "labels +Bug"]);
  });
});

describe("history items keep the board they were on when the event was written (phase 17)", () => {
  const items = (described: { rows: Part[][] }): Part[] => described.rows.flat().filter((part) => part.t === "item");
  it("a snapshot without a board is its event's board: a dependency recorded on intake before the move stays intake's", () => {
    // Written on intake (its board then) before the task moved to web; the panel now shows it on web.
    const before = describeEvent(event("item_updated", { item: card(), changes: [{ field: "dependencies", added: [{ id: "tsk_2", number: 2, title: "Schema" }] }] }, { board: "brd_intake" }), ctx);
    expect(items(before)).toEqual([{ t: "item", number: 2, title: "Schema", kind: "task", board: "brd_intake" }]);
    // Every change kind with item snapshots: projects and parents too.
    const project = describeEvent(event("item_updated", { item: card(), changes: [{ field: "project_id", to: { id: "prj_1", number: 7, title: "Q4" } }] }, { board: "brd_intake" }), ctx);
    expect(items(project)).toEqual([{ t: "item", number: 7, title: "Q4", kind: "task", board: "brd_intake" }]);
    // An explicit cross-board identity is kept.
    const cross = describeEvent(event("item_updated", { item: card(), changes: [{ field: "dependencies", added: [{ id: "tsk_9", number: 9, title: "Deploy", board: { id: "brd_ops", slug: "ops" } }] }] }, { board: "brd_intake" }), ctx);
    expect(items(cross)).toEqual([{ t: "item", number: 9, title: "Deploy", kind: "task", board: "brd_ops", slug: "ops" }]);
  });
});

describe("a move's cleared project and parent name the source board, in old and new events", () => {
  const from = { board_id: "brd_intake", slug: "intake", number: 3 };
  const to = { board_id: "brd_web", slug: "web", number: 42 };
  const moved = (changes: unknown[]): Part[][] => describeEvent(event("item_board_changed", { item: card({ number: 42 }), from, to, changes: [{ field: "board", from, to }, ...changes] }, { board: "brd_web" }), ctx).rows;
  const itemOf = (row: Part[] | undefined): Part[] => (row ?? []).filter((part) => part.t === "item");

  it("an event stored before the backend named their board: board-less cleared rows take the move's from board", () => {
    const rows = moved([
      { field: "project_id", from: { id: "prj_1", number: 1, title: "Q4" }, to: { id: "prj_9", number: 9, title: "Web Q4" } },
      { field: "parent_id", from: { id: "tsk_2", number: 2, title: "Epic" } },
    ]);
    // The cleared ones are the source board's; the project the move set (board-less) is the row's, the target.
    expect(itemOf(rows[1])).toEqual([
      { t: "item", number: 1, title: "Q4", kind: "task", board: "brd_intake", slug: "intake" },
      { t: "item", number: 9, title: "Web Q4", kind: "task", board: "brd_web" },
    ]);
    expect(itemOf(rows[2])).toEqual([{ t: "item", number: 2, title: "Epic", kind: "task", board: "brd_intake", slug: "intake" }]);
  });

  it("a new event's snapshots carry their board: it is used as recorded", () => {
    const rows = moved([{ field: "parent_id", from: { id: "tsk_2", number: 2, title: "Epic", board: { id: "brd_other", slug: "elsewhere" } } }]);
    expect(itemOf(rows[1])).toEqual([{ t: "item", number: 2, title: "Epic", kind: "task", board: "brd_other", slug: "elsewhere" }]);
  });
});

describe("a wait in the feed, shown like a comment", () => {
  interface Node {
    tag: string | null;
    text?: string;
    attrs: Record<string, string>;
    children: Node[];
  }
  /** A DOM with no HTML sink: the renderer can only create elements and text nodes. */
  const fakeDocument = (created: string[]): MdDocument<Node> => ({
    createElement(tag: string) {
      created.push(tag);
      const node: Node & MdElement<Node> = {
        tag,
        attrs: {},
        children: [],
        setAttribute: (name, value) => void (node.attrs[name] = value),
        append: (...nodes) => void node.children.push(...nodes),
      };
      return node;
    },
    createTextNode: (text: string) => ({ tag: null, text, attrs: {}, children: [] }),
  });
  const textOf = (nodes: readonly Node[]): string => nodes.map((n) => (n.tag === null ? (n.text ?? "") : textOf(n.children))).join("");
  const human = { id: "agt_h", name: "dana" };
  const question = 'Merge-ready. Should it **queue** now? <img src=x onerror="alert(1)"> [docs](javascript:alert(1))';

  it("heads an asked wait `waiting on @agent` and gives its question, unquoted, as markdown built safely", () => {
    const described = describeEvent(event("item_updated", { item: card(), changes: [{ field: "waiting_on", to: { agent: human, question } }] }), ctx);
    // The header line is the actor (`builder`, from the envelope) and this row: no question, no quotes.
    expect(describedText(described)).toEqual(["waiting on @dana"]);
    expect(described.rows.flat().some((part) => part.t === "text" && /[“”"]/.test(part.text))).toBe(false);
    expect(described.question).toBe(question);

    const created: string[] = [];
    const nodes = buildMarkdown(described.question ?? "", fakeDocument(created));
    for (const tag of created) expect(MARKDOWN_TAGS.has(tag), `tag ${tag}`).toBe(true);
    expect(created).toContain("strong");
    expect(created).not.toContain("img");
    // Raw HTML stays text; a script link is no link.
    expect(textOf(nodes)).toContain('<img src=x onerror="alert(1)">');
    const hrefs: string[] = [];
    const walk = (list: readonly Node[]): void => list.forEach((n) => (n.attrs.href !== undefined && hrefs.push(n.attrs.href), walk(n.children)));
    walk(nodes);
    expect(hrefs).toEqual([]);
  });

  it("re-asks show the new question; clears stay one line without one", () => {
    const reasked = describeEvent(event("item_updated", { item: card(), changes: [{ field: "waiting_on", from: { agent: other, question: "old" }, to: { agent: human, question: "new?" } }] }), ctx);
    expect(describedText(reasked)).toEqual(["waiting on @dana"]);
    expect(reasked.question).toBe("new?");
    const cleared = describeEvent(event("item_updated", { item: card(), changes: [{ field: "waiting_on", from: { agent: human, question } }] }), ctx);
    expect(describedText(cleared)).toEqual(["no longer waiting on @dana (cleared)"]);
    expect(cleared.question).toBeUndefined();
    const answered = describeEvent(event("comment_added", { comment: { id: "cmt_1", author: human, body: "Yes.", kind: "comment", created_at: 1000 }, changes: [{ field: "waiting_on", from: { agent: human, question }, comment: "cmt_1" }] }), ctx);
    expect(describedText(answered)).toEqual(["commented", "no longer waiting on @dana (answered by comment)"]);
    expect(answered.question).toBeUndefined();
  });
});

describe("describeEvent without changes (events before the history phase)", () => {
  it("renders an update as the field names, as before", () => {
    expect(text("item_updated", { item: card(), fields: ["labels"] })).toEqual(["changed labels"]);
    expect(text("item_updated", { item: card(), fields: ["pull_requests", "priority"] })).toEqual(["changed pull_requests, priority"]);
    expect(text("item_updated", { item: card() })).toEqual(["changed it"]);
    // An empty or wholly unknown change list falls back too.
    expect(text("item_updated", { item: card(), fields: ["waiting_on"], changes: [{ field: "waiting_on", to: "x" }] })).toEqual(["changed waiting_on"]);
  });

  it("renders a move with the current status names and categories", () => {
    const described = describeEvent(event("item_moved", { item: card({ status_id: "sts_review" }), from_status: "sts_doing", reason: "move" }), ctx);
    expect(describedText(described)).toEqual(["moved it In Progress → In Review"]);
    expect(text("item_moved", { item: card(), from_status: "sts_doing", reason: "move" })).toEqual(["reordered it"]);
    expect(text("item_moved", { item: card({ status_id: "sts_gone" }), from_status: "sts_doing", reason: "status_deleted" })).toEqual(["moved it In Progress → a status (its status was deleted)"]);
  });

  it("renders owner events without a reason", () => {
    expect(text("owner_changed", { item: card({ owner: other }) })).toEqual(["owner none → @xavier"]);
    expect(text("item_claimed", { item: card({ owner: actor }), from_status: "sts_doing" })).toEqual(["claimed it"]);
  });

  it("renders subscribers, comments, deletes and unknown kinds", () => {
    expect(text("subscribers_changed", { item: card(), added: [other], removed: [actor] })).toEqual(["subscribers +@xavier −@builder"]);
    expect(text("subscribers_changed", { item: card(), added: [], removed: [] })).toEqual(["changed the subscribers"]);
    const comment = { id: "cmt_1", item_id: "tsk_1", author: actor, body: "hi", kind: "progress", created_at: 5 };
    const described = describeEvent(event("comment_added", { comment, comment_count: 1 }), ctx);
    // Comments only: an older client's progress note reads as a comment.
    expect(describedText(described)).toEqual(["commented"]);
    expect(described.comment?.id).toBe("cmt_1");
    expect(text("item_deleted", { item_id: "tsk_1" })).toEqual(["deleted it"]);
    expect(text("description_revisions_purged", {})).toEqual(["purged older description revisions"]);
    expect(text("dependency_added", {})).toEqual(["dependency added"]);
  });
});

describe("wire facts from the backend", () => {
  it("accepts null snapshot sides and a null label color", () => {
    expect(text("item_updated", { item: card(), changes: [{ field: "project_id", from: null, to: { id: "prj_1", number: 1, title: "Alpha" } }] })).toEqual(["added to project #1 Alpha"]);
    expect(text("item_updated", { item: card(), changes: [{ field: "parent_id", from: { id: "tsk_9", number: 9, title: "Epic" }, to: null }] })).toEqual(["removed parent #9 Epic"]);
    const described = describeEvent(event("item_updated", { item: card(), changes: [{ field: "labels", added: [{ id: "lbl_1", name: "Bug", color: null }], removed: [] }] }), ctx);
    expect(described.rows[0]).toEqual([{ t: "text", text: "labels" }, { t: "label", name: "Bug", sign: "+" }]);
  });

  it("renders a claim's status change from its own snapshots", () => {
    expect(
      text("item_claimed", {
        item: card({ owner: actor, status_id: "sts_doing" }),
        from_status: "sts_todo",
        reason: "claimed",
        changes: [{ field: "status", from: { id: "sts_todo", name: "Ready (then)", category: "queued" }, to: { id: "sts_doing", name: "Doing (then)", category: "active" } }],
      }),
    ).toEqual(["claimed it Ready (then) → Doing (then)"]);
  });

  it("shows a subscriber change once: the item_updated echo is recognised and its row left out", () => {
    const echo = event("item_updated", { item: card(), fields: ["subscribers"], changes: [{ field: "subscribers", added: [other], removed: [] }] });
    expect(isSubscriberEcho(echo)).toBe(true);
    expect(isSubscriberEcho(event("item_updated", { item: card(), fields: ["subscribers"] }))).toBe(false);
    const mixed = event("item_updated", { item: card(), changes: [{ field: "subscribers", added: [other] }, { field: "priority", from: "low", to: "high" }] });
    expect(isSubscriberEcho(mixed)).toBe(false);
    expect(describedText(describeEvent(mixed, ctx))).toEqual(["priority Low → High"]);
  });
});
