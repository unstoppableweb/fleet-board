// The item panel's mention helpers (phase 15 and its follow-ups): how a
// mention chip reads, and whether a save has notes to show. Only the lazily
// loaded item panel imports this module, so it stays out of the first load
// (docs/agents/web.md, "Bundle budget").
import type { Agent, AgentRef, MentionOutcome } from "./api/types";
import { redactText } from "./safeLinks";

/**
 * How a mention reads, as agents read elsewhere in the UI (`agentLabel`):
 * the current display name with the handle, or the handle alone. The handle
 * is always shown, so a display name cannot pass for another agent; the chip
 * is bidi-isolated (`.mention`), so a display name cannot reorder the text
 * around it. Agent-written, so it shows no sign-in token (`redactText`).
 */
export function mentionLabel(agent: AgentRef, current: Pick<Agent, "name" | "display_name"> | undefined): string {
  const display = current?.display_name?.trim();
  return redactText(display && display !== agent.name ? `${display} (@${agent.name})` : `@${agent.name}`);
}

// ---- Write outcomes --------------------------------------------------------------

/**
 * Whether a save has something to tell the writer (names that mention no one,
 * mentioned agents who could not be subscribed or were not notified); the notes themselves are in
 * `mentionNotes.ts`, loaded only then.
 */
export function hasOutcomeNotes(outcome: MentionOutcome | undefined): outcome is MentionOutcome {
  // A malformed list only loads the notes, which read it defensively.
  return Boolean(
    outcome?.unresolved_mentions?.length || outcome?.unresolved_omitted || outcome?.not_subscribed?.length || outcome?.mention_notices?.some((n) => n?.notice === "rate_limited"),
  );
}
