import type { Accessor, JSX } from "solid-js";
import { SUBSCRIPTION_LEVELS, type Agent, type ItemCard, type SubscriptionLevel } from "../../api/types";
import { agentLabel } from "../../store/agents";
import type { ItemController } from "../../store/itemController";
import { Menu, type MenuItem } from "../../ui/Menu";
import { restoreItemFocus } from "../itemActions";
import { PresenceDot, type PresenceUi } from "../Presence";

export function SubscriberMenu(p: {
  agents?: Accessor<Agent[] | undefined>;
  card: Accessor<ItemCard>;
  controller: ItemController;
  subscriber?: string;
  level: Accessor<SubscriptionLevel | undefined>;
  levels: Accessor<boolean>;
  waiting: Accessor<boolean>;
  levelLabels: Record<SubscriptionLevel, string>;
  anchor: Accessor<HTMLElement | undefined>;
  addButton: Accessor<HTMLElement | undefined>;
  closed: () => void;
  presence: PresenceUi | null;
  save: (row: "subscribers", what: string, send: (version: number) => Promise<unknown>) => Promise<boolean>;
  joinLevel: (level: SubscriptionLevel) => void;
}): JSX.Element {
  const available = (): Agent[] => {
    const card = p.card();
    return (p.agents?.() ?? []).filter((agent) =>
      agent.state === "active" && agent.id !== card.owner?.id && !card.subscriber_ids?.includes(agent.id));
  };
  const items = (): MenuItem[] => p.agents
    ? available().map((agent) => ({
        id: agent.id,
        label: agentLabel(agent),
        icon: () => <PresenceDot ui={p.presence} agent={agent} />,
        testid: "subscriber-option",
        data: { agent: agent.id },
      }))
    : SUBSCRIPTION_LEVELS.map((level) => ({
        id: level,
        label: p.levelLabels[level],
        kind: "radio",
        checked: p.level() === level,
      }));
  const pick = (value: string): void => {
    if (p.agents) {
      void p.save("subscribers", "add a subscriber", (version) =>
        p.controller.addSubscribers([value], p.levels() ? "status" : undefined, version))
        .then(() => restoreItemFocus(p.addButton()));
      return;
    }
    const id = p.subscriber;
    const level = value as SubscriptionLevel;
    if (id === undefined) {
      p.joinLevel(level);
      return;
    }
    void p.save("subscribers", "change the subscription level", (version) =>
      p.controller.setSubscriptionLevel(id, level, version))
      .then(() => restoreItemFocus(p.anchor()));
  };
  return <Menu open waiting={p.waiting()} items={items()} anchor={p.anchor} returnFocus={p.anchor}
    label={p.agents ? "Add subscriber" : "Subscription level"}
    searchLabel={p.agents ? "Search agents" : undefined}
    autoFocus={p.agents ? "first" : "checked"}
    emptyText="No agents to add."
    onOpenChange={(open) => { if (!open) p.closed(); }}
    onSelect={(item) => pick(item.id)}
    testid={p.agents ? "subscriber-menu" : "subscription-level-menu"} />;
}
