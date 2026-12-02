// Presence as text (phase 14): the dot's title and aria-label, the Members
// panel's status. Plain text; names are agent-written and never markup.
import type { AgentId, AgentRef, Presence } from "./api/types";
import { ago } from "./time";

/** "active", "last seen 3h ago" / "never seen", "disabled", "expired". */
export function presenceText(presence: Presence, now: number): string {
  switch (presence.state) {
    case "active":
      return "active";
    case "disabled":
      return "disabled";
    case "expired":
      return "expired";
    default:
      return presence.last_seen_at !== undefined ? `last seen ${ago(presence.last_seen_at, now)}` : "never seen";
  }
}

/** "delegate of @x" for a delegate (phase 11's optional `parent`, a ref or a bare id), else null. */
export function delegateText(parent: AgentRef | AgentId | undefined): string | null {
  if (parent === undefined) return null;
  if (typeof parent === "string") return parent === "" ? null : `delegate of ${parent}`;
  return typeof parent.name === "string" && parent.name !== "" ? `delegate of @${parent.name}` : null;
}
