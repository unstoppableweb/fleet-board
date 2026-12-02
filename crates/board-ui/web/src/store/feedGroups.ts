// Collapsed activity (ARCHITECTURE §5 "Collapsed
// activity"): the feed's runs of events between comments, collapsed into one
// summary row that expands in place, as in Linear. Pure; the CLI's compact
// history (`crates/board/src/compact.rs`) follows the same rules, and the
// shared fixtures (`crates/board/tests/fixtures/activity-groups.json`) keep
// the two in step.
//
// - A run is the events between two comments.
// - These stay rows and split a run: the item's creation, the latest status
//   change of the loaded history, a status change with a message, a change of
//   `waiting_on`, and a duplicate mark.
// - Two or more other events in a row make a group; one alone stays a row.
// - The summary names the group's distinct fields in one fixed order.
// - A group's key is its first event's seq: a live event that joins the last
//   group keeps it, so the group stays open or closed.
import { createMemo, createSignal, untrack, type Accessor, type Setter } from "solid-js";
import type { EventEnvelope } from "../api/types";
import type { FeedEntry } from "./feed";

export type FeedGroup = { type: "group"; key: string; entries: readonly FeedEntry[]; fields: readonly string[]; summary: string };
export type FeedRow = FeedEntry | FeedGroup;

/** The summary's field names, in their fixed order. */
export const FIELD_ORDER = ["status", "priority", "estimate", "due date", "owner", "labels", "project", "parent", "title", "description", "pull requests", "links", "subscribers", "dependencies", "related tasks", "fields", "attachments", "board", "other details"] as const;

/** A change's or a legacy `fields` name, as the summary names it (own keys only: `fieldName`). */
const FIELD_NAMES: Record<string, string> = {
  status: "status",
  priority: "priority",
  estimate: "estimate",
  due: "due date",
  owner: "owner",
  labels: "labels",
  project_id: "project",
  project: "project",
  parent_id: "parent",
  parent: "parent",
  title: "title",
  description: "description",
  pull_requests: "pull requests",
  links: "links",
  subscribers: "subscribers",
  subscription_level: "subscribers",
  dependencies: "dependencies",
  dependents: "dependencies",
  open_deps: "dependencies",
  relations: "related tasks",
  fields: "fields",
  board: "board",
};
const FIELD_NAME = new Map(Object.entries(FIELD_NAMES));
const fieldName = (field: unknown): string => FIELD_NAME.get(String(field)) ?? "other details";

const STATUS_KINDS = new Set(["item_moved", "item_claimed", "item_released"]);
const DUPLICATE_RELATIONS = new Set(["related", "unrelated"]);

type Data = Record<string, unknown>;
const dataOf = (event: EventEnvelope): Data => (event.data !== null && typeof event.data === "object" ? (event.data as Data) : {});
const changesOf = (data: Data): Data[] | undefined => (Array.isArray(data.changes) ? data.changes.filter((c): c is Data => c !== null && typeof c === "object") : undefined);
const statusOf = (data: Data): unknown => (data.item !== null && typeof data.item === "object" ? (data.item as Data).status_id : undefined);

/** Whether the event changed the item's status (a legacy one: its `from_status` differs from the card's). */
export function isStatusChange(event: EventEnvelope): boolean {
  const data = dataOf(event);
  const changes = changesOf(data);
  if (changes !== undefined) return changes.some((c) => c.field === "status");
  return STATUS_KINDS.has(event.kind) && typeof data.from_status === "string" && data.from_status !== statusOf(data);
}

/** Events that stay rows (and split a run), but for the latest status change, which the caller knows. */
function staysVisible(event: EventEnvelope): boolean {
  const data = dataOf(event);
  if (event.kind === "item_created") return true;
  if (isStatusChange(event) && typeof data.message === "string" && data.message.trim() !== "") return true;
  const changes = changesOf(data);
  if (changes !== undefined ? changes.some((c) => c.field === "waiting_on") : Array.isArray(data.fields) && data.fields.includes("waiting_on")) return true;
  if (data.reason === "marked_duplicate" && (event.kind === "item_moved" || event.kind === "item_released")) return true;
  return event.kind === "relations_changed" && !DUPLICATE_RELATIONS.has(String(data.reason));
}

/** The summary names of one event's changes. */
export function eventFields(event: EventEnvelope): string[] {
  const data = dataOf(event);
  const names = new Set<string>();
  const changes = changesOf(data);
  switch (event.kind) {
    case "item_claimed":
    case "item_released":
    case "owner_changed":
      names.add("owner");
      break;
    case "subscribers_changed":
      names.add("subscribers");
      break;
    case "attachment_added":
    case "attachment_removed":
      names.add("attachments");
      break;
    case "relations_changed":
      names.add("related tasks");
      break;
    case "item_board_changed":
      names.add("board");
      break;
    case "description_revisions_purged":
      names.add("description");
      break;
    case "item_updated":
    case "item_moved":
      break;
    default:
      names.add("other details");
  }
  if (changes !== undefined) {
    for (const change of changes) {
      if (change.field !== "mentions") names.add(fieldName(change.field));
    }
  } else if (event.kind === "item_updated" && Array.isArray(data.fields)) {
    for (const field of data.fields) names.add(fieldName(field));
  } else if (event.kind === "item_moved") {
    names.add(isStatusChange(event) ? "status" : "other details");
  }
  if (names.size === 0) names.add("other details");
  return [...names];
}

/** "a", "a and b", "a, b and c". */
function list(names: readonly string[]): string {
  return names.length <= 1 ? (names[0] ?? "") : `${names.slice(0, -1).join(", ")} and ${names[names.length - 1]}`;
}

/** The summary text of a group of `count` events changing `fields` (the panel puts "Show " before it). */
export function groupSummary(count: number, fields: readonly string[]): string {
  return `${count} events: changed ${list(fields)}`;
}

function groupOf(entries: FeedEntry[], cache?: Map<string, FeedGroup>): FeedGroup {
  const first = entries[0] as FeedEntry;
  const key = `g:${first.seq}`;
  const held = cache?.get(key);
  if (held && held.entries.length === entries.length && held.entries.every((entry, k) => entry === entries[k])) return held;
  const named = new Set<string>();
  for (const entry of entries) if (entry.type === "event") for (const name of eventFields(entry.event)) named.add(name);
  const fields = FIELD_ORDER.filter((name) => named.has(name));
  return { type: "group", key, entries, fields, summary: groupSummary(entries.length, fields) };
}

/**
 * The feed's rows: runs of two or more collapsible events become groups.
 * With `cache` (one per feed), an unchanged group keeps its object, so a
 * keyed list does not rebuild its row.
 */
export function groupFeed(entries: readonly FeedEntry[], cache?: Map<string, FeedGroup>, pinned?: ReadonlySet<string>): FeedRow[] {
  let latestStatus = -1;
  for (const entry of entries) if (entry.type === "event" && isStatusChange(entry.event)) latestStatus = entry.seq;
  const rows: FeedRow[] = [];
  let run: FeedEntry[] = [];
  const flush = (): void => {
    if (run.length >= 2) rows.push(groupOf(run, cache));
    else rows.push(...run);
    run = [];
  };
  for (const entry of entries) {
    // `pinned` (the panel's): a row the viewer is using (its revision diff open) stays a row.
    if (entry.type === "comment" || entry.seq === latestStatus || staysVisible(entry.event) || pinned?.has(entry.key)) {
      flush();
      rows.push(entry);
    } else run.push(entry);
  }
  flush();
  if (cache !== undefined) {
    cache.clear();
    for (const row of rows) if (row.type === "group") cache.set(row.key, row);
  }
  return rows;
}

// The net view of an open group: one actor's changes of one field within 10
// minutes that end where they started ("A → B → A") fold into one "no net
// change" row. Only events of one kind that change that one field count; a
// change by another actor, by another kind of event, or a later one, starts
// again.
const NET_MS = 10 * 60_000;
const NET_FIELDS = new Set(["status", "priority", "estimate", "due", "title", "project_id", "parent_id"]);

export type NetRow = { type: "entry"; entry: FeedEntry } | { type: "noop"; key: string; field: string; actor: string; entries: readonly FeedEntry[] };

const valueKey = (value: unknown): string => (value !== null && typeof value === "object" ? String((value as Data).id ?? JSON.stringify(value)) : JSON.stringify(value ?? null));

/** Only plain edits and moves fold: a claim or a release also hands the item over, which must stay seen. */
const NET_KINDS = new Set(["item_updated", "item_moved"]);

/** The one net-view change of an event: its only change, of a field the net view folds. */
function netChange(event: EventEnvelope): { field: string; from: string; to: string } | undefined {
  if (!NET_KINDS.has(event.kind)) return undefined;
  const data = dataOf(event);
  const changes = changesOf(data);
  if (changes === undefined || changes.length !== 1) return undefined;
  const change = changes[0] as Data;
  const field = String(change.field);
  return NET_FIELDS.has(field) ? { field, from: valueKey(change.from), to: valueKey(change.to) } : undefined;
}

/**
 * The net view's rows. With `cache` (one per open group), a row whose entries
 * are unchanged keeps its object, so a keyed list keeps its DOM (focus, an
 * open revision diff) while live events join the group.
 */
export function netRows(group: FeedGroup, cache?: Map<string, NetRow>): NetRow[] {
  type Chain = { actor: string | null; kind: string; start: number; from: string; to: string; entries: FeedEntry[] };
  const chains = new Map<string, Chain>();
  const folded = new Map<FeedEntry, { field: string; chain: Chain }>();
  const close = (field: string): void => {
    const chain = chains.get(field);
    chains.delete(field);
    if (chain && chain.entries.length >= 2 && chain.from === chain.to) for (const entry of chain.entries) folded.set(entry, { field, chain });
  };
  for (const entry of group.entries) {
    if (entry.type !== "event") continue;
    const change = netChange(entry.event);
    if (change === undefined) {
      // Another kind of change to a folded field breaks its chain.
      for (const field of [...chains.keys()]) if ((changesOf(dataOf(entry.event)) ?? []).some((c) => c.field === field)) close(field);
      continue;
    }
    const chain = chains.get(change.field);
    if (chain && chain.actor === entry.event.actor && chain.kind === entry.event.kind && entry.at - chain.start <= NET_MS && chain.to === change.from) {
      chain.entries.push(entry);
      chain.to = change.to;
    } else {
      close(change.field);
      chains.set(change.field, { actor: entry.event.actor, kind: entry.event.kind, start: entry.at, from: change.from, to: change.to, entries: [entry] });
    }
  }
  for (const field of [...chains.keys()]) close(field);
  const rows: NetRow[] = [];
  const keep = (key: string, row: NetRow): NetRow => {
    const held = cache?.get(key);
    const same =
      held !== undefined &&
      (held.type === "entry" ? row.type === "entry" && held.entry === row.entry : row.type === "noop" && held.field === row.field && held.entries.length === row.entries.length && held.entries.every((e, k) => e === row.entries[k]));
    return same ? held : row;
  };
  for (const entry of group.entries) {
    const fold = folded.get(entry);
    if (fold === undefined) rows.push(keep(`e:${entry.key}`, { type: "entry", entry }));
    else if (fold.chain.entries[0] === entry) {
      const name = fieldName(fold.field);
      rows.push(keep(`n:${entry.seq}`, { type: "noop", key: `n:${entry.seq}`, field: name, actor: entry.type === "event" ? entry.event.actor_name : "", entries: fold.chain.entries }));
    }
  }
  if (cache !== undefined) {
    cache.clear();
    for (const row of rows) cache.set(row.type === "entry" ? `e:${row.entry.key}` : row.key, row);
  }
  return rows;
}

// The feed list's view of groups (a Solid memo; the panel's `Activity`).
/** A group's place in the feed, kept while its key stays: a live event that joins the group updates `group`. */
export type GroupSlot = { type: "slot"; key: string; group: Accessor<FeedGroup>; open: Accessor<boolean>; setOpen: Setter<boolean> };

/**
 * The feed's rows with one stable slot per group, so a keyed list keeps a
 * group's row (its open state, an open revision diff, focus) while live
 * events change it. A group keeps its slot while it keeps any of its events:
 * a live event that joins it at the end, and rows that join it at the start
 * (an older status change once a newer one is the latest, with the row
 * before it), change its key but not its slot.
 */
export function stableRows(rows: () => FeedRow[], using?: () => ReadonlySet<string>): Accessor<Array<Exclude<FeedRow, FeedGroup> | GroupSlot>> {
  type Held = { slot: GroupSlot; group: Accessor<FeedGroup>; set: Setter<FeedGroup> };
  let held: Held[] = [];
  return createMemo(() => {
    const list = rows();
    // Untracked: the slots' own signals are read and written here, never depended on.
    return untrack(() => {
      const kept: Held[] = [];
      const out = list.map((row) => {
        if (row.type !== "group") return row;
        const members = new Set(row.entries.map((entry) => entry.key));
        // Two groups that merge (a status change between them stops being the latest) keep the open one's slot.
        const candidates = held.filter((h) => !kept.includes(h) && (h.slot.key === row.key || h.group().entries.some((entry) => members.has(entry.key))));
        // `using` (the panel's): entries the viewer is using (an open revision diff). When open groups
        // merge, the one holding such an entry keeps its row, and the diff its state.
        const inUse = using?.() ?? new Set<string>();
        const same =
          candidates.find((h) => h.slot.open() && h.group().entries.some((entry) => inUse.has(entry.key))) ?? candidates.find((h) => h.slot.open()) ?? candidates[0];
        if (same !== undefined) {
          same.set(() => row);
          kept.push(same);
          return same.slot;
        }
        const [group, set] = createSignal(row);
        const [open, setOpen] = createSignal(false);
        const fresh: Held = { slot: { type: "slot", key: row.key, group, open, setOpen }, group, set };
        kept.push(fresh);
        return fresh.slot;
      });
      held = kept;
      return out;
    });
  });
}
