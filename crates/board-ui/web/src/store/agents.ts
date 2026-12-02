// The registered agents, for the owner and subscriber pickers.
import type { Agent, Rpc } from "../api/types";
import { redactText } from "../safeLinks";

const PAGE = 500;
const MAX_PAGES = 10;

/** Every registered agent (up to 5,000), by name. */
export async function listAgents(rpc: Rpc, signal?: AbortSignal): Promise<Agent[]> {
  const agents: Agent[] = [];
  let after: string | undefined;
  for (let page = 0; page < MAX_PAGES; page += 1) {
    const result = await rpc("list_agents", { limit: PAGE, after }, signal);
    agents.push(...result.items);
    if (result.next === undefined) break;
    after = result.next;
  }
  return agents.sort((a, b) => (a.name.toLowerCase() < b.name.toLowerCase() ? -1 : a.name.toLowerCase() > b.name.toLowerCase() ? 1 : 0));
}

/** How a picker names an agent: its display name and handle, or the handle; agent-written, so with no sign-in token (`redactText`). */
export function agentLabel(agent: Pick<Agent, "name" | "display_name">): string {
  return redactText(agent.display_name && agent.display_name !== agent.name ? `${agent.display_name} (@${agent.name})` : `@${agent.name}`);
}
