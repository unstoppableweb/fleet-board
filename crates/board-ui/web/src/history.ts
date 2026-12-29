// History entries in words and chips: one event of an item's history (or of
// a board's activity) described as rows of parts, rendered by
// `views/Activity.tsx` and asserted as plain text by the unit tests.
//
// Values come from the event's `changes` display snapshots (statuses,
// labels, agents, projects and parents as they were), so renamed or deleted
// things still render. Events written before the history phase carry no
// `changes` and render as before ("changed labels"). Every value is
// agent-written text: the view renders parts as text nodes, never HTML.
import { type AgentRef, type BoardPlace, type Comment, type EventEnvelope, type FieldValueChange, type HandoffReason, isCategoryOnly, type ItemChange, type ItemKind, type ItemSnapshot, type LabelSnapshot, type Link, type MentionSource, type Priority, type RelatedItem, type Relation, type ResolvedWaitAnswer, type StatusCategory, type StatusSnapshot, type SubscriptionLevel, type WaitingSnapshot, type WaitQuestion } from "./api/types";
import { redactText, shownTarget } from "./safeLinks";
import { readList, readRelation, readRepointed } from "./relations";

/** One piece of an entry's row. `sign` marks a set member added (+) or removed (−). */
export type Part =
  | { t: "text"; text: string }
  | { t: "status"; name: string; category: StatusCategory }
  | { t: "label"; name: string; color?: string; sign?: Sign }
  | { t: "agent"; name: string; sign?: Sign }
  | { t: "pr"; ref: string; sign?: Sign }
  /**
   * `board`: the item's board id when the part may name another one (a
   * related task, phase 16; a dependency or dependent), and `slug` that
   * board's slug when the event recorded it (its display name as it was).
   */
  | { t: "item"; number: number; title: string; kind: ItemKind; board?: string; slug?: string }
  /**
   * A task's board-local ref as recorded (a move's `from` and `to`, phase
   * 17): shown as `slug#n` (the slug as it was), linked by the board's id,
   * so a renamed board and an old number (an alias) still lead to the task.
   */
  | { t: "ref"; board: string; slug?: string; number: number }
  /** An attachment's name (agent-written text) and size in bytes. */
  | { t: "file"; name: string; size?: number }
  | { t: "revision"; revision: number };

export type Sign = "+" | "-";

export interface Described {
  /** The first row is the headline; later rows are further changes of the same event. */
  rows: Part[][];
  /** A status change's markdown message. */
  message?: string;
  /** The comment of a `comment_added`. */
  comment?: Comment;
  /**
   * The question of a wait asked (or asked again): agent-written markdown,
   * shown below the headline the way a comment's body is, through the
   * sanitising markdown renderer only.
   */
  question?: string;
  /** A structured wait's questions (`wait.questions`), shown compactly in place of `question`. */
  questions?: WaitQuestion[];
  /** The headline names its own subject (`@b became admin …`): no actor before it. */
  actorless?: boolean;
}

export interface DescribeContext {
  /** A status's current name and category, for events without snapshots. */
  status(id: string): { name: string; category: StatusCategory } | undefined;
}

const CATEGORIES: ReadonlySet<string> = new Set(["backlog", "queued", "active", "review", "blocked", "done"]);
const PRIORITIES: ReadonlySet<string> = new Set(["none", "low", "medium", "high", "urgent"]);
const REASONS: ReadonlySet<string> = new Set(["assigned", "claimed", "released", "stolen", "reopened", "agent_disabled", "marked_duplicate", "member_removed"]);
const PRIORITY_NAME: Record<string, string> = { none: "None", low: "Low", medium: "Medium", high: "High", urgent: "Urgent" };
const REASON_NAME: Record<string, string> = { agent_disabled: "agent disabled", marked_duplicate: "marked as a duplicate", member_removed: "member removed" };

function record(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value) ? (value as Record<string, unknown>) : {};
}

function isRecord(value: unknown): boolean {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const str = (value: unknown): value is string => typeof value === "string";

// ---- Decoders: defensive, a malformed entry is skipped -----------------------

export function readStatus(value: unknown): StatusSnapshot | undefined {
  const v = record(value);
  if (!str(v.id) || !str(v.name)) return undefined;
  return { id: v.id, name: v.name, category: str(v.category) && CATEGORIES.has(v.category) ? (v.category as StatusCategory) : "unknown" };
}

export function readAgent(value: unknown): AgentRef | undefined {
  const v = record(value);
  return str(v.id) && str(v.name) ? { id: v.id, name: v.name } : undefined;
}

function readLabel(value: unknown): LabelSnapshot | undefined {
  const v = record(value);
  if (!str(v.id) || !str(v.name)) return undefined;
  return str(v.color) ? { id: v.id, name: v.name, color: v.color } : { id: v.id, name: v.name };
}

function readItem(value: unknown): ItemSnapshot | undefined {
  const v = record(value);
  if (!str(v.id) || typeof v.number !== "number" || !str(v.title)) return undefined;
  const board = record(v.board);
  // Another board's task (cross-board dependencies); a malformed board reads as this one's.
  return str(board.id) && str(board.slug) ? { id: v.id, number: v.number, title: v.title, board: { id: board.id, slug: board.slug } } : { id: v.id, number: v.number, title: v.title };
}

/** Where a moved task was or went (phase 17): its board, that board's slug as it was, its number there. */
export function readPlace(value: unknown): BoardPlace | undefined {
  const v = record(value);
  if (!str(v.board_id) || typeof v.number !== "number") return undefined;
  return str(v.slug) ? { board_id: v.board_id, slug: v.slug, number: v.number } : { board_id: v.board_id, number: v.number };
}

/** A board place as a ref part: `web#42`, linked to that board's item route. */
function refPart(place: BoardPlace): Part {
  return place.slug !== undefined ? { t: "ref", board: place.board_id, slug: place.slug, number: place.number } : { t: "ref", board: place.board_id, number: place.number };
}

/** A move's headline: `moved from intake#3 to web#42`, both refs links. */
function movedRow(from: BoardPlace, to: BoardPlace): Part[] {
  return [text("moved from"), refPart(from), text("to"), refPart(to)];
}

function readLink(value: unknown): string | Link | undefined {
  if (str(value)) return value;
  const v = record(value);
  return str(v.kind) && str(v.target) ? ({ kind: v.kind, target: v.target } as Link) : undefined;
}

/** A string-valued map (a fields change's `unset`); non-string values are skipped. */
function stringMap(value: unknown): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [key, entry] of Object.entries(record(value))) if (str(entry)) out[key] = entry;
  return out;
}

/** A fields change's `set`: `{key: {from?, to}}`; an entry without a string `to` is skipped. */
function fieldChanges(value: unknown): Record<string, FieldValueChange> {
  const out: Record<string, FieldValueChange> = {};
  for (const [key, entry] of Object.entries(record(value))) {
    const v = record(entry);
    if (!str(v.to)) continue;
    out[key] = str(v.from) ? { from: v.from, to: v.to } : { to: v.to };
  }
  return out;
}

function list<T>(value: unknown, read: (v: unknown) => T | undefined): T[] {
  if (!Array.isArray(value)) return [];
  const out: T[] = [];
  for (const entry of value) {
    const read_ = read(entry);
    if (read_ !== undefined) out.push(read_);
  }
  return out;
}

/** An estimate's points: a whole number, 0 to 64; anything else reads as none. */
function points(value: unknown): number | undefined {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 64 ? value : undefined;
}

function priority(value: unknown): Priority | undefined {
  return str(value) ? ((PRIORITIES.has(value) ? value : "unknown") as Priority) : undefined;
}

function readWaiting(value: unknown): WaitingSnapshot | undefined {
  const v = record(value);
  const agent = readAgent(v.agent);
  if (!agent || !str(v.question)) return undefined;
  const questions = readQuestions(v.questions);
  return { agent, question: v.question, ...(str(v.wait_id) ? { wait_id: v.wait_id } : {}), ...(questions ? { questions } : {}) };
}

/** A structured wait's questions (`wait.questions`), read defensively; undefined when absent or unreadable. */
export function readQuestions(value: unknown): WaitQuestion[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const out: WaitQuestion[] = [];
  for (const raw of value) {
    const q = record(raw);
    if (!str(q.id) || !str(q.header) || !str(q.question)) continue;
    const options = Array.isArray(q.options)
      ? q.options.flatMap((o) => {
          const r = record(o);
          return str(r.label) ? [{ label: r.label, ...(str(r.description) ? { description: r.description } : {}) }] : [];
        })
      : [];
    out.push({
      id: q.id,
      header: q.header,
      question: q.question,
      ...(options.length > 0 ? { options } : {}),
      ...(q.multi_select === true ? { multi_select: true } : {}),
      ...(typeof q.recommended === "number" ? { recommended: q.recommended } : {}),
      ...(str(q.context) ? { context: q.context } : {}),
    });
  }
  return out.length > 0 ? out : undefined;
}

/** A structured wait's resolved answers, read defensively. */
export function readAnswers(value: unknown): ResolvedWaitAnswer[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const out: ResolvedWaitAnswer[] = [];
  for (const raw of value) {
    const a = record(raw);
    if (!str(a.question_id)) continue;
    const selected = Array.isArray(a.selected)
      ? a.selected.flatMap((s) => {
          const r = record(s);
          return typeof r.index === "number" && str(r.label) ? [{ index: r.index, label: r.label }] : [];
        })
      : [];
    out.push({ question_id: a.question_id, ...(selected.length > 0 ? { selected } : {}), ...(str(a.freeform) ? { freeform: a.freeform } : {}) });
  }
  return out;
}

const LEVELS: ReadonlySet<string> = new Set(["all", "status", "none"]);

function level(value: unknown): SubscriptionLevel | undefined {
  return str(value) ? ((LEVELS.has(value) ? value : "unknown") as SubscriptionLevel) : undefined;
}

const SOURCE_KINDS: ReadonlySet<string> = new Set(["title", "description", "comment"]);

/** A mention change's `source`; an unknown kind reads as `unknown`. */
function mentionSource(value: unknown): MentionSource | undefined {
  const v = record(value);
  if (!str(v.kind)) return undefined;
  const kind = (SOURCE_KINDS.has(v.kind) ? v.kind : "unknown") as MentionSource["kind"];
  return str(v.comment_id) ? { kind, comment_id: v.comment_id } : { kind };
}

/** One `changes` entry, or undefined when it is malformed or of a field this client does not know. */
export function readChange(value: unknown): ItemChange | undefined {
  if (!isRecord(value)) return undefined;
  const v = record(value);
  const scalar = <T>(read: (x: unknown) => T | undefined): { from?: T; to?: T } => {
    const from = read(v.from);
    const to = read(v.to);
    return { ...(from !== undefined ? { from } : {}), ...(to !== undefined ? { to } : {}) };
  };
  const set = <T>(read: (x: unknown) => T | undefined): { added: T[]; removed: T[] } => ({ added: list(v.added, read), removed: list(v.removed, read) });
  switch (v.field) {
    case "status":
      return { field: "status", ...scalar(readStatus) };
    case "priority":
      return { field: "priority", ...scalar(priority) };
    case "estimate":
      return { field: "estimate", ...scalar(points) };
    case "due":
      return { field: "due", ...scalar((x) => (str(x) ? x : undefined)) };
    case "title":
      return { field: "title", ...scalar((x) => (str(x) ? x : undefined)) };
    case "project_id":
    case "parent_id":
      return { field: v.field, ...scalar(readItem) };
    case "milestone_id":
      return { field: "milestone_id", ...scalar((x) => (str(x) ? x : undefined)) };
    case "owner":
      return { field: "owner", ...scalar(readAgent) };
    case "description":
      return typeof v.revision === "number" ? { field: "description", revision: v.revision } : undefined;
    case "labels":
      return { field: "labels", ...set(readLabel) };
    case "pull_requests":
      return { field: "pull_requests", ...set((x) => (str(x) ? x : undefined)) };
    case "links":
      return { field: "links", ...set(readLink) };
    case "subscribers":
      return { field: "subscribers", ...set(readAgent) };
    case "dependencies":
    case "dependents":
      return { field: v.field, ...set(readItem) };
    case "waiting_on": {
      // Neither side readable: malformed, skipped.
      const sides = scalar(readWaiting);
      if (sides.from === undefined && sides.to === undefined) return undefined;
      const answers = readAnswers(v.answers);
      return { field: "waiting_on", ...sides, ...(str(v.comment) ? { comment: v.comment } : {}), ...(answers && answers.length > 0 ? { answers } : {}), ...(v.target_expired === true ? { targetExpired: true } : {}) };
    }
    case "fields":
      return { field: "fields", set: fieldChanges(v.set), unset: stringMap(v.unset) };
    case "subscription_level": {
      const agent = readAgent(v.agent);
      return agent ? { field: "subscription_level", agent, ...scalar(level) } : undefined;
    }
    case "mentions": {
      const source = mentionSource(v.source);
      return source ? { field: "mentions", source, ...set(readAgent) } : undefined;
    }
    case "relations":
      return { field: "relations", added: readList(v.added, readRelation), removed: readList(v.removed, readRelation), repointed: readList(v.repointed, readRepointed) };
    case "board": {
      const from = readPlace(v.from);
      const to = readPlace(v.to);
      return from && to ? { field: "board", from, to } : undefined;
    }
    default:
      return undefined;
  }
}

/** The event's `changes`, or undefined when it carries none (an event from before the history phase). */
export function readChanges(data: unknown): ItemChange[] | undefined {
  const raw = record(data).changes;
  if (!Array.isArray(raw)) return undefined;
  return list(raw, readChange);
}

/** The hand-off reason of an owner event (unknown values read as `unknown`), or undefined when absent. */
export function readReason(data: unknown): HandoffReason | undefined {
  const raw = record(data).reason;
  if (!str(raw)) return undefined;
  return (REASONS.has(raw) ? raw : "unknown") as HandoffReason;
}

export function readComment(value: unknown): Comment | undefined {
  const v = record(value);
  if (!str(v.id) || !str(v.body) || typeof v.created_at !== "number") return undefined;
  return value as Comment;
}

// ---- Description -------------------------------------------------------------

const text = (value: string): Part => ({ t: "text", text: value });
const statusPart = (s: { name: string; category: StatusCategory }): Part => ({ t: "status", name: s.name, category: s.category });
const agentPart = (a: AgentRef | undefined): Part => (a ? { t: "agent", name: a.name } : text("none"));

/** `kind=target`, an access link's token values redacted. */
function linkText(link: string | Link): string {
  if (!str(link)) return `${link.kind}=${shownTarget(link.target)}`;
  const eq = link.indexOf("=");
  return eq < 0 ? link : link.slice(0, eq + 1) + shownTarget(link.slice(eq + 1));
}

/** The parts of a set change: `+a +b −c`. */
function setParts<T>(added: readonly T[] | undefined, removed: readonly T[] | undefined, part: (value: T, sign: Sign) => Part): Part[] {
  return [...(added ?? []).map((v) => part(v, "+")), ...(removed ?? []).map((v) => part(v, "-"))];
}

/** One change as a row; null for an empty set change. */
export function changeRow(change: ItemChange, viewKind: ItemKind = "task"): Part[] | null {
  switch (change.field) {
    case "status":
      return [text("status"), change.from ? statusPart(change.from) : text("none"), text("→"), change.to ? statusPart(change.to) : text("none")];
    case "priority":
      return [text(`priority ${PRIORITY_NAME[change.from ?? "none"] ?? "Unknown"} → ${PRIORITY_NAME[change.to ?? "none"] ?? "Unknown"}`)];
    case "estimate":
      // The points: a history row reads the same whatever the board's scale is now.
      return [text(`estimate ${change.from ?? "none"} → ${change.to ?? "none"}`)];
    case "due":
      // The date as stored: a history row reads the same for every reader. A project calls it its target date.
      return [text(`${viewKind === "project" ? "target date" : "due"} ${change.from ?? "none"} → ${change.to ?? "none"}`)];
    case "title":
      return [text(`renamed from ${change.from ?? ""} to ${change.to ?? ""}`)];
    case "project_id":
    case "parent_id": {
      const what = change.field === "project_id" ? "project" : "parent";
      const kind = change.field === "parent_id" ? "task" : viewKind;
      // A snapshot on another board (a move clears the source board's project and parent) keeps that board.
      const item = (s: ItemSnapshot): Part =>
        s.board ? { t: "item", number: s.number, title: s.title, kind, board: s.board.id, slug: s.board.slug } : { t: "item", number: s.number, title: s.title, kind };
      if (change.from && change.to) return [text(`moved from ${what}`), item(change.from), text("to"), item(change.to)];
      if (change.to) return [text(change.field === "project_id" ? "added to project" : "set parent"), item(change.to)];
      if (change.from) return [text(change.field === "project_id" ? "removed from project" : "removed parent"), item(change.from)];
      return null;
    }
    case "milestone_id":
      return change.from && change.to ? [text("changed milestone")] : change.to ? [text("set milestone")] : change.from ? [text("cleared milestone")] : null;
    case "owner":
      return [text("owner"), agentPart(change.from), text("→"), agentPart(change.to)];
    case "description":
      return [text("description edited"), { t: "revision", revision: change.revision }];
    case "labels": {
      const parts = setParts(change.added, change.removed, (l, sign): Part => ({ t: "label", name: l.name, ...(l.color ? { color: l.color } : {}), sign }));
      return parts.length > 0 ? [text("labels"), ...parts] : null;
    }
    case "pull_requests": {
      const parts = setParts(change.added, change.removed, (ref, sign): Part => ({ t: "pr", ref, sign }));
      return parts.length > 0 ? [text("pull requests"), ...parts] : null;
    }
    case "links": {
      const parts = setParts(change.added, change.removed, (l, sign): Part => text(`${sign === "+" ? "+" : "−"}${linkText(l)}`));
      return parts.length > 0 ? [text("links"), ...parts] : null;
    }
    case "subscribers": {
      const parts = setParts(change.added, change.removed, (a, sign): Part => ({ t: "agent", name: a.name, sign }));
      return parts.length > 0 ? [text("subscribers"), ...parts] : null;
    }
    case "dependencies":
      return dependencyRows(change.added, change.removed)[0] ?? null;
    case "dependents":
      return dependentRows(change.added, change.removed)[0] ?? null;
    case "waiting_on": {
      // The question is not part of the row: `describeEvent` gives it as the entry's `question`.
      // A marker for an expired target: the wait stays, nothing is asked again.
      if (change.targetExpired) return [text("wait target"), { t: "agent", name: (change.to ?? change.from)?.agent.name ?? "" }, text("expired")];
      if (change.to) return [text("waiting on"), { t: "agent", name: change.to.agent.name }];
      if (change.from) return [text("no longer waiting on"), { t: "agent", name: change.from.agent.name }, text(change.answers !== undefined ? `(answered ${change.answers.length === 1 ? "1 question" : `${change.answers.length} questions`})` : change.comment !== undefined ? "(answered by comment)" : "(cleared)")];
      return null;
    }
    case "fields":
      return fieldRows(change.set, change.unset)[0] ?? null;
    case "subscription_level": {
      const who: Part = { t: "agent", name: change.agent.name };
      if (change.from === undefined && change.to === undefined) return null;
      if (change.to === undefined) return [text("unsubscribed"), who];
      if (change.from === undefined) return [text("subscribed"), who, text(change.to === "none" ? LEVEL_NAME.none : `at ${LEVEL_NAME[change.to]}`)];
      return [text("changed the level of"), who, text(`from ${LEVEL_NAME[change.from]} to ${LEVEL_NAME[change.to]}`)];
    }
    case "mentions":
      return mentionRows(change.source, change.added, change.removed)[0] ?? null;
    case "relations":
      return relationRows(change.added, change.removed, change.repointed)[0] ?? null;
    case "board":
      return movedRow(change.from, change.to);
  }
}

/** A related task as an item part (tasks: links go to the task view, on its own board when elsewhere). */
const relatedPart = (item: RelatedItem): Part => ({ t: "item", number: item.number, title: item.title, kind: "task", board: item.board_id });

/**
 * Relation changes as seen from the item, one row each: `marked it as a
 * duplicate of #7 Title`, `no longer a duplicate of #7 Title`, `marked #12
 * Title as a duplicate of it`, `#12 Title is no longer a duplicate of it`,
 * `related it to #9 Title`, `unrelated it from #9 Title`; then `moved the
 * dependents #3 #4 to the canonical task` for edges a mark moved.
 */
export function relationRows(added: readonly Relation[] | undefined, removed: readonly Relation[] | undefined, repointed?: readonly RelatedItem[]): Part[][] {
  const rows: Part[][] = [];
  const row = (relation: Relation, add: boolean): void => {
    const item = relatedPart(relation.item);
    switch (relation.kind) {
      case "duplicates":
        rows.push(add ? [text("marked it as a duplicate of"), item] : [text("no longer a duplicate of"), item]);
        break;
      case "duplicated_by":
        rows.push(add ? [text("marked"), item, text("as a duplicate of it")] : [item, text("is no longer a duplicate of it")]);
        break;
      case "related":
        rows.push(add ? [text("related it to"), item] : [text("unrelated it from"), item]);
        break;
      default:
        rows.push([text(add ? "added a relation to" : "removed a relation to"), item]);
    }
  };
  for (const relation of removed ?? []) row(relation, false);
  for (const relation of added ?? []) row(relation, true);
  if (repointed !== undefined && repointed.length > 0) {
    rows.push([text(repointed.length === 1 ? "moved the dependent" : "moved the dependents"), ...repointed.map(relatedPart), text("to the canonical task")]);
  }
  return rows;
}

/** Why a `relations_changed` happened, when its rows do not say it themselves. */
const RELATIONS_REASON: Record<string, string> = {
  repointed: "(re-pointed: its canonical was marked a duplicate)",
  replaced: "(the duplicate was marked a duplicate of another task)",
  reopened: "(the duplicate was reopened)",
  deleted: "(the other task was deleted)",
};

/** Where a mention change happened, in words. */
const SOURCE_NAME: Record<MentionSource["kind"], string> = { title: "the title", description: "the description", comment: "the comment", unknown: "the text" };

/** Agent chips, as the subscriber rows show them. */
function agentList(agents: readonly AgentRef[]): Part[] {
  return agents.map((a): Part => ({ t: "agent", name: a.name }));
}

/**
 * A mention change, one row for the added and one for the removed:
 * `mentioned @a @b in the description`, `removed the mention of @c from the title`.
 */
function mentionRows(source: MentionSource, added: readonly AgentRef[] | undefined, removed: readonly AgentRef[] | undefined): Part[][] {
  const where = SOURCE_NAME[source.kind];
  const rows: Part[][] = [];
  if (added && added.length > 0) rows.push([text("mentioned"), ...agentList(added), text(`in ${where}`)]);
  if (removed && removed.length > 0) rows.push([text(removed.length === 1 ? "removed the mention of" : "removed the mentions of"), ...agentList(removed), text(`from ${where}`)]);
  return rows;
}

/** A subscription level in history rows. */
const LEVEL_NAME: Record<SubscriptionLevel, string> = { all: "all activity", status: "status changes", none: "muted", unknown: "an unknown level" };


/**
 * A fields change, one row per key (sorted, sets first): `set model to opus`,
 * `set fleet.session to ses_b (was ses_a)`, `removed brief (was docs/brief.md)`.
 * Values are agent-written text.
 */
function fieldRows(set: Readonly<Record<string, FieldValueChange>> | undefined, unset: Readonly<Record<string, string>> | undefined): Part[][] {
  const sorted = <T>(map: Readonly<Record<string, T>> | undefined): Array<[string, T]> =>
    Object.entries(map ?? {}).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  return [
    ...sorted(set).map(([key, change]): Part[] => [text(redactText(`set ${key} to ${change.to}${change.from !== undefined ? ` (was ${change.from})` : ""}`))]),
    ...sorted(unset).map(([key, previous]): Part[] => [text(redactText(`removed ${key} (was ${previous})`))]),
  ];
}

/**
 * A dependency or dependent as an item part. They are tasks, so links go to
 * the task view, on the task's own board when the snapshot names another.
 */
function taskPart(s: ItemSnapshot): Part {
  return s.board ? { t: "item", number: s.number, title: s.title, kind: "task", board: s.board.id, slug: s.board.slug } : { t: "item", number: s.number, title: s.title, kind: "task" };
}

/** A dependency change, one row per task: `added dependency #12 Title`, `removed dependency ops#12 Title`. */
function dependencyRows(added: readonly ItemSnapshot[] | undefined, removed: readonly ItemSnapshot[] | undefined): Part[][] {
  const row = (verb: string) => (s: ItemSnapshot): Part[] => [text(`${verb} dependency`), taskPart(s)];
  return [...(added ?? []).map(row("added")), ...(removed ?? []).map(row("removed"))];
}

/** A dependents change (on the dependency), one row per task: `web#5 Title now depends on this`, `#5 Title no longer depends on this`. */
function dependentRows(added: readonly ItemSnapshot[] | undefined, removed: readonly ItemSnapshot[] | undefined): Part[][] {
  const row = (words: string) => (s: ItemSnapshot): Part[] => [taskPart(s), text(words)];
  return [...(added ?? []).map(row("now depends on this")), ...(removed ?? []).map(row("no longer depends on this"))];
}

/** Rows of every change; `skip` leaves out fields the headline already shows. */
function changeRows(changes: readonly ItemChange[], viewKind: ItemKind, skip: ReadonlySet<string> = new Set()): Part[][] {
  const rows: Part[][] = [];
  for (const change of changes) {
    if (skip.has(change.field)) continue;
    if (change.field === "dependencies") {
      rows.push(...dependencyRows(change.added, change.removed));
      continue;
    }
    if (change.field === "dependents") {
      rows.push(...dependentRows(change.added, change.removed));
      continue;
    }
    if (change.field === "fields") {
      rows.push(...fieldRows(change.set, change.unset));
      continue;
    }
    if (change.field === "mentions") {
      rows.push(...mentionRows(change.source, change.added, change.removed));
      continue;
    }
    if (change.field === "relations") {
      rows.push(...relationRows(change.added, change.removed, change.repointed));
      continue;
    }
    const row = changeRow(change, viewKind);
    if (row !== null) rows.push(row);
  }
  return rows;
}

/** Fields of an `item_updated` that a dependency's progress changes on its dependents (no `changes` entry). */
const DEP_COUNTERS: ReadonlySet<string> = new Set(["open_deps", "dep_count"]);

/** A dependents' counter update in words: `blocked by 2 open dependencies`, `all dependencies done`. */
function depCountersRow(item: Record<string, unknown>): Part[] {
  const open = typeof item.open_deps === "number" ? item.open_deps : 0;
  if (open > 0) return [text(`blocked by ${open} open ${open === 1 ? "dependency" : "dependencies"}`)];
  return [text(typeof item.dep_count === "number" && item.dep_count > 0 ? "all dependencies done" : "no dependencies left")];
}

/** Board fields in words, for a `board_updated` without structured changes. */
const BOARD_FIELD: Record<string, string> = { slug: "slug", name: "name", description: "description" };

function wordList(words: readonly string[]): string {
  return words.length <= 1 ? (words[0] ?? "") : `${words.slice(0, -1).join(", ")} and ${words[words.length - 1] as string}`;
}

const policyText = (policy: unknown): string => (policy === "owner" ? "set moves to owner only" : "set moves to anyone");

/**
 * A `board_updated` as rows: the move policy from its recorded change (else
 * the summary's), "edited the instructions", and the other fields by name.
 */
function boardUpdatedRows(data: Record<string, unknown>): Part[][] {
  const fields = Array.isArray(data.fields) ? data.fields.filter(str) : [];
  const changes = Array.isArray(data.changes) ? data.changes.map(record) : [];
  const rows: Part[][] = [];
  const policy = changes.find((change) => change.field === "move_policy");
  if (policy !== undefined) rows.push([text(policyText(policy.to))]);
  else if (fields.includes("move_policy")) rows.push([text(policyText(record(data.board).move_policy))]);
  if (fields.includes("instructions")) rows.push([text("edited the instructions")]);
  // A former slug released: the event's `released_alias`.
  const released = str(data.released_alias) ? [data.released_alias] : [];
  for (const slug of released) rows.push([text(`released the former slug ${slug}`)]);
  const others = fields.filter((field) => field !== "move_policy" && field !== "instructions" && !(field === "aliases" && released.length > 0)).map((field) => BOARD_FIELD[field] ?? field.replaceAll("_", " "));
  if (others.length > 0) rows.push([text(`updated the board's ${wordList(others)}`)]);
  return rows.length > 0 ? rows : [[text("updated the board")]];
}

/** A membership or role event about `agent`. */
function memberDescribed(kind: string, data: Record<string, unknown>): Described {
  const agent = agentPart(readAgent(data.agent));
  const auto = data.auto === true;
  const adminMade = data.admin === true;
  switch (kind) {
    case "member_joined":
      if (adminMade) {
        const role = data.role === "admin" ? "as admin to the board" : "to the board";
        return { rows: [[text("added"), agent, text(role)]] };
      }
      return { rows: [auto ? [agent, text("joined the board (made an owner or subscriber)")] : [agent, text("joined the board")]], actorless: true };
    case "member_left":
      if (adminMade) return { rows: [[text("removed"), agent, text("from the board")]] };
      return { rows: [[agent, text("left the board")]], actorless: true };
    default: {
      const admin = data.role === "admin";
      if (auto) return { rows: [[agent, text(admin ? "became admin when the last admin was disabled" : "became a member")]], actorless: true };
      return { rows: [[text("made"), agent, text(admin ? "an admin" : "a member")]] };
    }
  }
}

/** The owner row of a hand-off event: `owner @a → @b (stolen)`. */
function ownerRow(from: AgentRef | undefined, to: AgentRef | undefined, reason: HandoffReason | undefined): Part[] {
  const row: Part[] = [text("owner"), agentPart(from), text("→"), agentPart(to)];
  if (reason !== undefined && reason !== "unknown") row.push(text(`(${REASON_NAME[reason] ?? reason})`));
  return row;
}

/**
 * One event in words and chips. `viewKind` is the board view's kind (links
 * to related items stay in it).
 */
export function describeEvent(event: EventEnvelope, context: DescribeContext, viewKind: ItemKind = "task"): Described {
  const described = onEventBoard(describeRows(event, context, viewKind), event.board);
  // A wait asked or asked again: the actor (`@name` in the item feed), `waiting on @agent`, then its question like a comment's body.
  let question: string | undefined;
  let questions: WaitQuestion[] | undefined;
  for (const change of readChanges(event.data) ?? []) {
    if (change.field !== "waiting_on" || !change.to || change.targetExpired) continue;
    question = change.to.question;
    questions = change.to.questions;
  }
  if (question === undefined) return described;
  return questions === undefined ? { ...described, question } : { ...described, question, questions };
}

/**
 * Item parts whose snapshot named no board are on the board the event was
 * written on (a snapshot carries `board` only when it differs from it). The
 * item may have moved since (phase 17): the panel then shows the event on
 * another board, so each part names its own board and links there, never
 * the panel's board with the old number. Explicit boards are kept.
 */
function onEventBoard(described: Described, board: string | undefined): Described {
  if (board === undefined) return described;
  const rows = described.rows.map((row) => row.map((part): Part => (part.t === "item" && part.board === undefined ? { ...part, board } : part)));
  return { ...described, rows };
}

function describeRows(event: EventEnvelope, context: DescribeContext, viewKind: ItemKind): Described {
  const data = record(event.data);
  const item = record(data.item);
  const changes = readChanges(data);
  const message = str(data.message) && data.message.trim() !== "" ? data.message : undefined;
  const withMessage = (rows: Part[][]): Described => (message ? { rows, message } : { rows });
  const statusOf = (id: unknown): { name: string; category: StatusCategory } =>
    (str(id) ? context.status(id) : undefined) ?? { name: "a status", category: "unknown" };
  /** The status transition of a status-changing event: snapshots when recorded, else current names. */
  const transition = (): Part[] => {
    const recorded = changes?.find((c) => c.field === "status");
    if (recorded?.field === "status" && (recorded.from || recorded.to)) {
      if (recorded.from?.id === recorded.to?.id) return [];
      return [recorded.from ? statusPart(recorded.from) : text("none"), text("→"), recorded.to ? statusPart(recorded.to) : text("none")];
    }
    if (data.from_status === item.status_id) return [];
    return [statusPart(statusOf(data.from_status)), text("→"), statusPart(statusOf(item.status_id))];
  };
  const rest = (skip: string[]): Part[][] => changeRows(changes ?? [], viewKind, new Set(skip));
  const reason = readReason(data);
  const previous = readAgent(data.previous_owner);
  const owner = readAgent(item.owner);
  switch (event.kind) {
    case "item_created": {
      const recorded = changes?.find((c) => c.field === "status");
      const initial = recorded?.field === "status" && recorded.to ? statusPart(recorded.to) : statusPart(statusOf(item.status_id));
      return { rows: [[text("created it in"), initial], ...rest(["status"])] };
    }
    case "item_updated": {
      if (changes !== undefined) {
        // Subscriber changes have their own `subscribers_changed` event, shown there.
        const rows = rest(["subscribers"]);
        if (rows.length > 0) return { rows };
      }
      const fields = Array.isArray(data.fields) ? data.fields.map(String) : [];
      // A dependency done, reopened or deleted: only the counters changed.
      if (fields.length > 0 && fields.every((field) => DEP_COUNTERS.has(field))) return { rows: [depCountersRow(item)] };
      // Its status was reclassified: the card's projected category changed, nothing else.
      if (isCategoryOnly(fields)) {
        const category = str(item.status_category) && CATEGORIES.has(item.status_category) ? item.status_category : undefined;
        return { rows: [[text(category !== undefined ? `status reclassified as ${category}` : "status reclassified")]] };
      }
      // Before the history phase: the field names only.
      return { rows: [[text(fields.length > 0 ? `changed ${fields.join(", ")}` : "changed it")]] };
    }
    case "item_moved": {
      // A mark of a task already in Duplicate keeps its status but replaces
      // the canonical (and may move dependents): never a reorder.
      if (data.reason === "marked_duplicate" && transition().length === 0) return withMessage([[text("marked it as a duplicate")], ...rest(["status"])]);
      if (data.from_status === item.status_id && transition().length === 0) return withMessage([[text("reordered it")]]);
      const head: Part[] = [text("moved it"), ...transition()];
      if (data.reason === "status_deleted") head.push(text("(its status was deleted)"));
      if (data.reason === "marked_duplicate") head.push(text("(marked as a duplicate)"));
      return withMessage([head, ...rest(["status"])]);
    }
    case "item_claimed":
    case "item_released": {
      const head: Part[] = [text(event.kind === "item_claimed" ? "claimed it" : "released it"), ...transition()];
      const rows: Part[][] = [head];
      // A hand-off from someone else (a steal, a release for another, an
      // agent disabled) names both sides; a plain claim or release does not.
      const handedOver = previous !== undefined && previous.name !== event.actor_name && previous.id !== owner?.id;
      if (handedOver || (reason !== undefined && reason !== "claimed" && reason !== "released" && reason !== "unknown")) {
        rows.push(ownerRow(previous, owner, reason));
      }
      return withMessage([...rows, ...rest(["status", "owner"])]);
    }
    case "owner_changed":
      return { rows: [ownerRow(previous, owner, reason), ...rest(["owner"])] };
    case "subscribers_changed": {
      const parts = setParts(list(data.added, readAgent), list(data.removed, readAgent), (a, sign): Part => ({ t: "agent", name: a.name, sign }));
      return { rows: [parts.length > 0 ? [text("subscribers"), ...parts] : [text("changed the subscribers")]] };
    }
    case "comment_added": {
      const comment = readComment(data.comment);
      // Comments only: a progress note (an older client's kind) reads as a comment. A reply (comment threads) says so.
      const row = [text(str(data.reply_to) || str(comment?.reply_to) ? "replied to a comment" : "commented")];
      // Its mentions (`changes`, phase 15), below the headline.
      const rows = [row, ...rest([])];
      return comment ? { rows, comment } : { rows };
    }
    case "item_deleted":
      return { rows: [[text("deleted it")]] };
    case "item_board_changed": {
      // One entry (history skips the departure row): "moved from intake#3 to
      // web#42", then what the move changed (status, labels dropped, project
      // and parent cleared), and the optional message.
      const recorded = changes?.find((c) => c.field === "board");
      const from = recorded?.field === "board" ? recorded.from : readPlace(data.from);
      const to = recorded?.field === "board" ? recorded.to : readPlace(data.to);
      const head: Part[] = from && to ? movedRow(from, to) : [text("moved it to another board")];
      // The cleared project and parent are source-board items. Since
      // their snapshots carry that board (used as recorded);
      // events stored before then omit it, so a board-less cleared one takes
      // the move's `from` board. Any other board-less snapshot (the project
      // the move set) is the row's board (`onEventBoard`).
      const source = from ? { id: from.board_id, slug: from.slug ?? from.board_id } : undefined;
      const cleared = (changes ?? []).map((c): ItemChange =>
        source !== undefined && (c.field === "project_id" || c.field === "parent_id") && c.from !== undefined && c.from.board === undefined ? { ...c, from: { ...c.from, board: source } } : c,
      );
      return withMessage([head, ...changeRows(cleared, viewKind, new Set(["board"]))]);
    }
    case "relations_changed": {
      const rows = relationRows(readList(data.added, readRelation), readList(data.removed, readRelation));
      if (rows.length === 0) return { rows: [[text("changed its relations")]] };
      const why = str(data.reason) ? RELATIONS_REASON[data.reason] : undefined;
      if (why !== undefined) (rows[0] as Part[]).push(text(why));
      return { rows };
    }
    case "attachment_added":
    case "attachment_removed": {
      const file = record(data.attachment);
      const added = event.kind === "attachment_added";
      const onComment = str(file.comment_id);
      if (!str(file.name)) return { rows: [[text(added ? "attached a file" : "removed an attachment")]] };
      const part: Part = typeof file.size === "number" ? { t: "file", name: file.name, size: file.size } : { t: "file", name: file.name };
      const head: Part[] = [text(added ? "attached" : "removed the attachment"), part];
      if (onComment) head.push(text(added ? "to a comment" : "from a comment"));
      return { rows: [head] };
    }
    case "description_revisions_purged":
      return { rows: [[text("purged older description revisions")]] };
    case "thread_resolved":
      return { rows: [[text("resolved a comment thread")]] };
    case "thread_reopened":
      return { rows: [[text("reopened a comment thread")]] };
    case "board_updated":
      return { rows: boardUpdatedRows(data) };
    case "member_joined":
    case "member_left":
    case "member_role_changed":
      return memberDescribed(event.kind, data);
    default:
      return { rows: [[text(event.kind.replaceAll("_", " "))]] };
  }
}

/**
 * An `item_updated` whose recorded changes are only subscribers: the daemon
 * writes it next to the `subscribers_changed` event of the same change, so
 * feeds leave it out and the change shows once.
 */
export function isSubscriberEcho(event: EventEnvelope): boolean {
  if (event.kind !== "item_updated") return false;
  const changes = readChanges(event.data);
  return changes !== undefined && changes.length > 0 && changes.every((change) => change.field === "subscribers");
}

/** `item:version` of an event's card, when it carries one. */
export function cardKey(event: EventEnvelope): string | undefined {
  const item = record(record(event.data).item);
  return event.item !== undefined && typeof item.version === "number" ? `${event.item}:${item.version}` : undefined;
}

/**
 * The events without each `subscribers_changed` whose write's `item_updated`
 * (same item, same card version) is in the list with a `subscription_level`
 * change: that one says the same with the level ("subscribed @x at status
 * changes"), so the change shows once. Pairs from before subscription levels
 * keep the `subscribers_changed` (their `item_updated` is the echo instead).
 */
export function withoutSubscriberPairs(events: readonly EventEnvelope[], reverse = false): EventEnvelope[] {
  const leveled = new Set<string>();
  for (const event of events) {
    if (event.kind !== "item_updated" || !(readChanges(event.data) ?? []).some((c) => c.field === "subscription_level")) continue;
    const key = cardKey(event);
    if (key !== undefined) leveled.add(key);
  }
  const out: EventEnvelope[] = [];
  const keep = (event: EventEnvelope): boolean => leveled.size === 0 || event.kind !== "subscribers_changed" || !leveled.has(cardKey(event) ?? "");
  if (reverse) {
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const event = events[i] as EventEnvelope;
      if (keep(event)) out.push(event);
    }
  } else {
    for (const event of events) if (keep(event)) out.push(event);
  }
  return out;
}

/**
 * Whether an event is a move's departure row (`item_board_changed` with
 * `departure`, on the source board's feed, phase 17). An item's history and
 * item-scoped activity show the move once, from its arrival row; only the
 * source board's own feed shows the departure.
 */
export function isDeparture(event: EventEnvelope): boolean {
  return event.kind === "item_board_changed" && record(event.data).departure === true;
}

/** Whether an event records a subscription level change (the Subscribers activity filter selects it). */
export function hasLevelChange(event: EventEnvelope): boolean {
  return event.kind === "item_updated" && (readChanges(event.data) ?? []).some((c) => c.field === "subscription_level");
}

/** Whether an event records a mention change (the Mentions activity filter selects it). */
export function hasMentionChange(event: EventEnvelope): boolean {
  return (event.kind === "item_created" || event.kind === "item_updated" || event.kind === "comment_added") && (readChanges(event.data) ?? []).some((c) => c.field === "mentions");
}

/** A row as plain text (tests, titles): chips by name, signs as + and −. */
export function partsText(parts: readonly Part[]): string {
  return parts
    .map((part) => {
      switch (part.t) {
        case "text":
          return part.text;
        case "status":
          return part.name;
        case "label":
        case "pr":
        case "agent": {
          const value = part.t === "agent" ? `@${part.name}` : part.t === "pr" ? part.ref : part.name;
          return part.sign === undefined ? value : `${part.sign === "+" ? "+" : "−"}${value}`;
        }
        case "item":
          return `${part.slug ?? ""}#${part.number} ${part.title}`;
        case "ref":
          return `${part.slug ?? part.board}#${part.number}`;
        case "file":
          return part.name;
        case "revision":
          return `(revision ${part.revision})`;
      }
    })
    .join(" ");
}

/** Every row as text, one line each. */
export function describedText(described: Described): string[] {
  return described.rows.map(partsText);
}
