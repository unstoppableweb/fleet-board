import type { Accessor, JSX } from "solid-js";
import { SUBSCRIPTION_LEVELS, type Agent, type SubscriptionLevel } from "../../api/types";
import { agentLabel } from "../../store/agents";
import { Menu, type MenuItem } from "../../ui/Menu";

export function SubscriberMenu(p: {
  agents?: Accessor<Agent[]>;
  level: Accessor<SubscriptionLevel | undefined>;
  levelLabels: Record<SubscriptionLevel, string>;
  anchor: Accessor<HTMLElement>;
  closed: () => void;
  presence: (agent: Agent) => JSX.Element;
  add: (id: string) => void;
  pick: (level: SubscriptionLevel) => void;
}): JSX.Element {
  const items = (): MenuItem[] => p.agents
    ? p.agents().map((agent) => ({
        id: agent.id,
        label: agentLabel(agent),
        icon: () => p.presence(agent),
        testid: "subscriber-option",
        data: { agent: agent.id },
      }))
    : SUBSCRIPTION_LEVELS.map((level) => ({
        id: level,
        label: p.levelLabels[level],
        kind: "radio",
        checked: p.level() === level,
      }));
  return <Menu open items={items()} anchor={p.anchor} returnFocus={p.anchor}
    label={p.agents ? "Add subscriber" : "Subscription level"}
    searchLabel={p.agents ? "Search agents" : undefined}
    autoFocus={p.agents ? "first" : "checked"}
    emptyText="No agents to add."
    onOpenChange={(open) => { if (!open) p.closed(); }}
    onSelect={(item) => p.agents ? p.add(item.id) : p.pick(item.id as SubscriptionLevel)}
    testid={p.agents ? "subscriber-menu" : "subscription-level-menu"} />;
}
