// Moving a task to another board (phase 17, manifest feature `item.move_board`):
// the dialog's preview, framework-agnostic and pure, so it is unit-tested as
// data. It mirrors the daemon's rules (`move_item_board` in
// docs/ARCHITECTURE.md) from what the target board's reads say; the daemon decides on submit, and
// its refusal is shown when the board changed between the preview and the
// move. Imported only by the lazy dialog, so none of it is in the first load.
import { observeBoards } from "./store/observeBoards";
import { MAX_BOARD_MEMBERS, type AgentRef, type BoardSummary, type ItemCard, type Label, type LabelId, type Rpc, type Status, type StatusCategory } from "./api/types";

/** Where the task's status goes on the target. */
export type StatusMapping =
  /** The target's first task status (by position) in the task's category. */
  | { kind: "status"; status: Status }
  /** A task in the source's Duplicate-role status with a canonical goes to the target's (seeded on first use). */
  | { kind: "duplicate"; status?: Status }
  /**
   * A hosted Duplicate-role task whose card omits `duplicate_of`: either an
   * orphaned duplicate or a duplicate whose canonical is on an ungranted
   * board. Default submit sends no status so the daemon decides; picking a
   * status overrides it when orphaned.
   */
  | { kind: "duplicate_unknown"; fallback?: Status; category: StatusCategory }
  /** The target has no task status in the category: refused unless a status is picked. */
  | { kind: "none"; category: StatusCategory };

/** The statuses a move may name explicitly: the target's task statuses, never its Duplicate-role one. */
export function pickableStatuses(target: readonly Status[]): Status[] {
  return target.filter((status) => status.kind === "task" && status.role !== "duplicate").sort((a, b) => a.position - b.position);
}

/**
 * The category mapping (step 4): the same category's first status by position;
 * the Duplicate role to the Duplicate role only when a canonical target exists
 * (`duplicateOf === true`). In hosted mode an ungranted canonical omits
 * `duplicate_of` on the card, so a Duplicate-role task with no visible
 * `duplicate_of` yields `duplicate_unknown` instead of blocking the move.
 */
export function mapStatus(
  source: { category: StatusCategory; role?: string },
  target: readonly Status[],
  duplicateOf = false,
  hosted = false,
): StatusMapping {
  if (source.role === "duplicate") {
    if (duplicateOf) {
      const status = target.find((s) => s.kind === "task" && s.role === "duplicate");
      return status ? { kind: "duplicate", status } : { kind: "duplicate" };
    }
    if (hosted) {
      const fallback = pickableStatuses(target).find((s) => s.category === source.category);
      return fallback
        ? { kind: "duplicate_unknown", fallback, category: source.category }
        : { kind: "duplicate_unknown", category: source.category };
    }
  }
  const status = pickableStatuses(target).find((s) => s.category === source.category);
  return status ? { kind: "status", status } : { kind: "none", category: source.category };
}

/**
 * The `status` a move sends: none for a linked duplicate (`kind: "duplicate"`,
 * where the daemon refuses an explicit status), none for the default choice
 * (`""`, including `duplicate_unknown`, so the daemon applies its rule), else
 * the picked id.
 */
export function statusParam(mapping: StatusMapping | undefined, picked: string): string | undefined {
  if (mapping?.kind === "duplicate" || picked === "") return undefined;
  return picked;
}

/**
 * Labels by name, case-insensitively, onto the target's labels that apply to
 * tasks (step 6). A task carries at most one label of a group, so of the
 * mapped labels in one target group only the first by folded name (then id)
 * is kept, as the daemon keeps it; the others are dropped.
 */
export interface LabelMapping {
  kept: Array<{ from: Pick<Label, "id" | "name">; to: Label }>;
  dropped: Array<Pick<Label, "id" | "name">>;
}

export function mapLabels(source: ReadonlyArray<Pick<Label, "id" | "name">>, target: readonly Label[]): LabelMapping {
  const byName = new Map<string, Label>();
  for (const label of target) {
    if (label.applies_to === "project") continue;
    const key = label.name.toLowerCase();
    if (!byName.has(key)) byName.set(key, label);
  }
  // The one label each target group keeps: the first mapped one by folded name, then id.
  const chosen = new Map<LabelId, Label>();
  for (const label of source) {
    const to = byName.get(label.name.toLowerCase());
    if (to?.group === undefined) continue;
    const held = chosen.get(to.group);
    if (held === undefined || foldOrder(to, held) < 0) chosen.set(to.group, to);
  }
  const kept: LabelMapping["kept"] = [];
  const dropped: LabelMapping["dropped"] = [];
  const seen = new Set<LabelId>();
  for (const label of source) {
    const to = byName.get(label.name.toLowerCase());
    if (to && !seen.has(to.id) && (to.group === undefined || chosen.get(to.group)?.id === to.id)) {
      seen.add(to.id);
      kept.push({ from: label, to });
    } else dropped.push(label);
  }
  return { kept, dropped };
}

/** The daemon's label order: folded name, then id. */
function foldOrder(a: Label, b: Label): number {
  const x = a.name.toLowerCase();
  const y = b.name.toLowerCase();
  if (x !== y) return x < y ? -1 : 1;
  return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
}

/** One person the move touches: the owner, a subscriber, the waited-on agent. */
export interface Person {
  agent: AgentRef;
  /** Whether the agent is active (joining requires it); undefined when not known (treated as active). */
  active?: boolean;
}

/** Who the move auto-joins to the target (step 7), and whether that passes the member limit. */
export interface JoinPreview {
  /** Active non-members, auto-joined in the move. */
  join: AgentRef[];
  /** Inactive non-members: not joined, and they keep their ownership, subscription or wait. */
  inactive: AgentRef[];
  /** The joins would pass the board's member limit: the whole move is refused. */
  overLimit: boolean;
}

export function previewJoins(people: readonly Person[], members: ReadonlySet<string>, memberCount: number, limit = MAX_BOARD_MEMBERS): JoinPreview {
  const seen = new Set<string>();
  const join: AgentRef[] = [];
  const inactive: AgentRef[] = [];
  for (const person of people) {
    if (seen.has(person.agent.id) || members.has(person.agent.id)) continue;
    seen.add(person.agent.id);
    if (person.active === false) inactive.push(person.agent);
    else join.push(person.agent);
  }
  return { join, inactive, overLimit: memberCount + join.length > limit };
}

/** The attachment quota (step 9): what the item's files add to the target, when the quota is known. */
export interface QuotaPreview {
  files: number;
  bytes: number;
  /** The per-board quota (manifest `limits.attachment_board_quota_bytes`), if announced. */
  quota?: number;
  /** The item's files alone pass the quota: refused whatever the target holds. */
  over: boolean;
}

export function previewQuota(sizes: readonly number[], quota: number | undefined): QuotaPreview {
  const bytes = sizes.reduce((sum, size) => sum + (Number.isFinite(size) && size > 0 ? size : 0), 0);
  return { files: sizes.length, bytes, ...(quota !== undefined ? { quota } : {}), over: quota !== undefined && bytes > quota };
}

/** The labels a card carries, by id, with their names from the source catalog (unknown ids are skipped). */
export function sourceLabels(ids: readonly LabelId[] | undefined, label: (id: LabelId) => Pick<Label, "id" | "name"> | undefined): Array<Pick<Label, "id" | "name">> {
  const out: Array<Pick<Label, "id" | "name">> = [];
  for (const id of ids ?? []) {
    const found = label(id);
    if (found) out.push(found);
  }
  return out;
}

/** Pages of `list_members` or `list_boards` read before giving up (500 each). */
const MAX_PAGES = 4;
const PAGE = 500;

/**
 * Whether `self` is a member of `board`: pages until the agent is found or
 * the list ends (its order is not by id, so no page proves absence early).
 * Undefined when it cannot be told (a failed read, or more pages than the
 * member limit allows): the daemon decides.
 */
export async function isMember(rpc: Rpc, board: string, self: string, signal?: AbortSignal): Promise<boolean | undefined> {
  return (await allMembers(rpc, board, signal, self))?.has(self);
}

/** Reads the board's members, or stops once it finds the requested agent. */
export async function allMembers(rpc: Rpc, board: string, signal?: AbortSignal, stopAt?: string): Promise<Set<string> | undefined> {
  try {
    const ids = new Set<string>();
    let after: string | undefined;
    for (let page = 0; page < MAX_PAGES; page += 1) {
      signal?.throwIfAborted();
      const result = await rpc("list_members", { board, limit: PAGE, ...(after !== undefined ? { after } : {}) }, signal);
      for (const member of result.items) ids.add(member.agent.id);
      if (result.next === undefined || (stopAt !== undefined && ids.has(stopAt))) return ids;
      after = result.next;
    }
    return stopAt === undefined ? ids : undefined;
  } catch {
    return undefined;
  }
}

/**
 * The manifest feature behind `list_boards { member: true }`:
 * only the boards the caller is a member of. Kept here, not in `api/types.ts`,
 * so the constant stays in the dialog's lazy chunk (the first load must not
 * grow). The daemon filters before keyset paging, for authenticated agents only.
 */
export const MEMBER_BOARDS_FEATURE = "board.list_member_filter";

/** Whether the daemon filters `list_boards` by membership (its manifest's features). */
export function hasMemberBoards(features: readonly string[] | undefined): boolean {
  return features?.includes(MEMBER_BOARDS_FEATURE) === true;
}

/** Pages of `list_boards` read for the picker (500 each). */
const MAX_BOARD_PAGES = 4;

/**
 * The boards other than the task's board. Filter by membership when the
 * daemon supports it. A failed page throws so the dialog can offer Retry.
 */
export async function moveBoards(rpc: Rpc, exclude: string, member: boolean, signal: AbortSignal): Promise<BoardSummary[]> {
  const boards: BoardSummary[] = [];
  let after: string | undefined;
  for (let page = 0; page < MAX_BOARD_PAGES; page += 1) {
    signal.throwIfAborted();
    const result = await rpc("list_boards", { ...(member ? { member } : {}), limit: PAGE, ...(after !== undefined ? { after } : {}) }, signal);
    boards.push(...result.items.filter((board) => board.id !== exclude));
    if (result.next === undefined) break;
    after = result.next;
  }
  signal.throwIfAborted();
  return observeBoards(rpc, boards);
}

/** Pages of a board's projects read for the picker (500 each): far past any real board. */
const MAX_PROJECT_PAGES = 40;

/** Every project of `board`, paged until the cursor ends; what was read so far when a page fails. */
export async function allProjects(rpc: Rpc, board: string, signal?: AbortSignal, strict = false): Promise<ItemCard[]> {
  const projects: ItemCard[] = [];
  let after: string | undefined;
  try {
    for (let page = 0; page < MAX_PROJECT_PAGES; page += 1) {
      const result = await rpc("list_items", { board, kind: "project", limit: PAGE, ...(after !== undefined ? { after } : {}) }, signal);
      projects.push(...result.items);
      if (result.next === undefined) break;
      after = result.next;
    }
  } catch (error) {
    if (strict) throw error;
    // The picker offers what was read; "No project" always works.
  }
  return projects;
}

/** Runs `work` over `items`, at most `width` at a time. */
export async function pool<T>(items: readonly T[], width: number, work: (item: T) => Promise<void>): Promise<void> {
  let next = 0;
  const lane = async (): Promise<void> => {
    while (next < items.length) {
      const item = items[next] as T;
      next += 1;
      await work(item);
    }
  };
  await Promise.all(Array.from({ length: Math.min(width, items.length) }, lane));
}
