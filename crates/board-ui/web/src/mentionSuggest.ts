// The `@` autocomplete's helpers (phase 15): only the lazily loaded list
// (`views/MentionMenu.tsx`) imports this module, so it stays out of the
// first-load bundle. The character rules are `mentions.ts`'s, shared with the
// renderer.
import type { Agent, BoardRole, Rpc } from "./api/types";
import { charBefore, isAgentName, NAME_CHAR, NOT_BEFORE } from "./mentions";

/** The `@prefix` being typed at the caret: where its `@` is and the prefix (lowercase). */
export interface MentionQuery {
  start: number;
  prefix: string;
}

/**
 * The mention being typed just before `caret`, or null: an `@` at the start
 * or after a character that cannot precede a mention, followed by name
 * characters up to the caret (at most 64).
 */
export function mentionQuery(value: string, caret: number): MentionQuery | null {
  if (caret < 1 || caret > value.length) return null;
  let k = caret;
  while (k > 0 && caret - k < 64 && NAME_CHAR.test(value[k - 1] ?? "")) k -= 1;
  if (k === 0 || value[k - 1] !== "@") return null;
  const at = k - 1;
  if (at > 0 && NOT_BEFORE.test(charBefore(value, at))) return null;
  const prefix = value.slice(k, caret).toLowerCase();
  if (prefix !== "" && !/^[a-z0-9]/.test(prefix)) return null;
  return { start: at, prefix };
}

/** At most this many suggestions. */
export const MAX_SUGGESTIONS = 8;

/**
 * The agents to suggest for `prefix`: active ones whose handle or display
 * name starts with it. An exact handle comes first (a board member's before
 * another agent's or human's); then board members, then other agents and
 * humans; within each, handles starting with it, then display names starting
 * with it, each by handle.
 */
export function suggestAgents(agents: readonly Agent[], members: ReadonlySet<string>, prefix: string, limit = MAX_SUGGESTIONS): Agent[] {
  const p = prefix.toLowerCase();
  const matches = agents.filter((a) => a.state === "active" && isAgentName(a.name) && (a.name.startsWith(p) || (a.display_name ?? "").toLowerCase().startsWith(p)));
  const rank = (a: Agent): number => (a.name === p ? (members.has(a.id) ? 0 : 1) : (members.has(a.id) ? 0 : 2) + (a.name.startsWith(p) ? 2 : 3));
  matches.sort((a, b) => rank(a) - rank(b) || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  return matches.slice(0, limit);
}

/** A modifier key alone is no action of the user's. */
export const MODIFIER_KEYS: ReadonlySet<string> = new Set(["Shift", "Control", "Alt", "Meta", "AltGraph", "CapsLock"]);

/** The row to highlight: the agent the user moved to (arrow keys, the pointer) while it is listed, else the first. */
export function highlightedIndex(rows: readonly { id: string }[], activeId: string | null): number {
  const at = activeId === null ? -1 : rows.findIndex((row) => row.id === activeId);
  return at < 0 ? 0 : at;
}

/** The value and caret after picking `name` for `query` (typed up to `caret`): `@name ` replaces `@prefix`. */
export function insertMention(value: string, query: MentionQuery, caret: number, name: string): { value: string; caret: number } {
  const inserted = `@${name} `;
  // A space already after the caret is not doubled.
  const rest = value.slice(caret);
  const tail = rest.startsWith(" ") ? rest.slice(1) : rest;
  return { value: value.slice(0, query.start) + inserted + tail, caret: query.start + inserted.length };
}

/** The ids of a board's members (a board has at most 1,000), for ranking the suggestions. */
export async function listMemberIds(rpc: Rpc, board: string): Promise<Set<string>> {
  return new Set((await listMemberRoles(rpc, board)).keys());
}

/** A board's members by agent id, with their role (absent before `board.roles`): the rich input's chips show it. */
export async function listMemberRoles(rpc: Rpc, board: string): Promise<Map<string, BoardRole | undefined>> {
  const roles = new Map<string, BoardRole | undefined>();
  let after: string | undefined;
  for (let page = 0; page < 2; page += 1) {
    const result = await rpc("list_members", { board, limit: 500, after });
    for (const member of result.items) roles.set(member.agent.id, member.role);
    if (result.next === undefined) break;
    after = result.next;
  }
  return roles;
}
