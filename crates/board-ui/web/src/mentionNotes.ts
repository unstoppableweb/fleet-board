// What a save tells the writer about its @mentions (phase 15): names that
// mention no one, and mentioned agents who could not be subscribed. Kept out
// of the first load: the editors that use it are lazy chunks, and the comment
// box imports it only when a save has something to say (`hasOutcomeNotes` in
// `mentionOutcome.ts`).
import { recognizedMentions } from "./richText";
import type { MentionOutcome } from "./api/types";

const UNRESOLVED_REASON: Record<string, string> = { unknown: "no such agent", disabled: "disabled", limit: "too many mentions" };
const NOT_SUBSCRIBED_REASON: Record<string, string> = { subscriber_limit: "the item has the most subscribers it can have", membership_limit: "the board has the most members it can have" };

/**
 * What to tell the writer after a save (non-blocking): names that mention no
 * one, mentioned agents who could not be subscribed, and those an hourly
 * limit kept from being notified. Empty when all went through.
 */
export function outcomeNotes(outcome: MentionOutcome | undefined): string[] {
  if (!outcome) return [];
  const notes: string[] = [];
  const unresolved = Array.isArray(outcome.unresolved_mentions) ? outcome.unresolved_mentions : [];
  const omitted = typeof outcome.unresolved_omitted === "number" && outcome.unresolved_omitted > 0 ? outcome.unresolved_omitted : 0;
  if (unresolved.length > 0 || omitted > 0) {
    const names = unresolved.map((u) => `@${String(u.name)} (${UNRESOLVED_REASON[u.reason] ?? "not resolved"})`);
    if (omitted > 0) names.push(`${omitted} more`);
    notes.push(`Not mentioned: ${names.join(", ")}.`);
  }
  const unsubscribed = Array.isArray(outcome.not_subscribed) ? outcome.not_subscribed : [];
  if (unsubscribed.length > 0) {
    const names = unsubscribed.map((n) => `@${String(n.agent?.name ?? "?")} (${NOT_SUBSCRIBED_REASON[n.reason] ?? "could not subscribe"})`);
    notes.push(`Mentioned but not subscribed: ${names.join(", ")}.`);
  }
  const notices = Array.isArray(outcome.mention_notices) ? outcome.mention_notices : [];
  const limited = notices.filter((n) => n?.notice === "rate_limited").map((n) => `@${String(n.agent?.name ?? "?")}`);
  if (limited.length > 0) notes.push(`Mentioned but not notified (hourly limit): ${limited.join(", ")}.`);
  return notes;
}

/**
 * The check after posting (#56 gate, M2): a name the editor read as a mention (and showed as a
 * chip) that the daemon neither mentioned nor reported unresolved was read differently there
 * (as code, a link or a URL), so nobody was notified. Says so, one note for all of them.
 * Nothing when the daemon omitted unresolved names (it can't be told apart then).
 */
export function missedMentions(body: string, outcome: MentionOutcome | undefined): string[] {
  if (!outcome || (typeof outcome.unresolved_omitted === "number" && outcome.unresolved_omitted > 0)) return [];
  // The daemon omits an empty `mentioned` list: no one was mentioned. (The caller runs this only
  // when the daemon parses mentions at all.)
  const mentioned = Array.isArray(outcome.mentioned) ? outcome.mentioned : [];
  const known = new Set<string>();
  for (const agent of mentioned) if (typeof agent?.name === "string") known.add(agent.name.toLowerCase());
  for (const u of Array.isArray(outcome.unresolved_mentions) ? outcome.unresolved_mentions : []) if (typeof u?.name === "string") known.add(u.name.toLowerCase());
  const missed = [...new Set([...recognizedMentions(body).values()].map((name) => name.toLowerCase()))].filter((name) => !known.has(name));
  if (missed.length === 0) return [];
  return [`Not mentioned: ${missed.map((name) => `@${name}`).join(", ")} (the server read ${missed.length === 1 ? "it" : "them"} as code, a link or a URL).`];
}
