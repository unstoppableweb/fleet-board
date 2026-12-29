import type { Accessor, JSX } from "solid-js";
import { SUBSCRIPTION_LEVELS, type Agent, type EstimateScale, type EventEnvelope, type MilestoneId, type SubscriptionLevel } from "../../api/types";
import type { ItemController } from "../../store/itemController";
import { Menu, type MenuItem } from "../../ui/Menu";
import { restoreItemFocus } from "../itemActions";
import type { PresenceUi } from "../Presence";
import type { PropertyKind } from "./model";
import PropertyMenu from "./PropertyMenu";
import { pickerMembers, type PropertyTarget } from "./target";
import { MemberPicker } from "./MemberPicker";

export type PanelMenuKind = PropertyKind | "estimate" | "milestone" | "subscriber" | "subscription-level";

const live = (a?: HTMLElement, b?: HTMLElement): HTMLElement | undefined =>
  a?.isConnected ? a : b?.isConnected ? b : undefined;

export function PanelMenu(p: {
  open: { kind: PanelMenuKind; anchor: HTMLElement; back: HTMLElement; subscriber?: string; project?: string };
  target: PropertyTarget;
  controller: ItemController;
  level: Accessor<SubscriptionLevel | undefined>;
  levels: Accessor<boolean>;
  waiting: Accessor<boolean>;
  levelLabels: Record<SubscriptionLevel, string>;
  closed: (restore: boolean) => void;
  notice?: string;
  presence: PresenceUi | null;
  save: (row: PropertyKind | "subscribers", what: string, send: (version: number) => Promise<unknown>) => Promise<boolean>;
  what: Record<PropertyKind | "estimate" | "milestone", string>;
  agents: Accessor<Agent[] | undefined>;
  titleSearch: boolean;
  estimateScale: () => EstimateScale | undefined;
  setEstimate: (points: number | null) => void;
  setMilestone: (id: MilestoneId | null, project?: string) => void;
  tap?: (fn: (event: EventEnvelope) => void) => () => void;
  onReload?: (fn: () => void) => () => void;
  joinLevel: (level: SubscriptionLevel) => void;
}): JSX.Element {
  const kind = p.open.kind;
  if (kind !== "subscriber" && kind !== "subscription-level") {
    return (
      <PropertyMenu
        kind={kind}
        target={p.target}
        anchor={() => live(p.open.anchor)}
        returnFocus={() => live(p.open.back, p.open.anchor)}
        closed={() => p.closed(true)}
        saving={p.waiting()}
        notice={p.notice}
        save={(prop, send) => p.save(prop, p.what[prop], send)}
        agents={p.agents}
        titleSearch={p.titleSearch}
        searchable
        estimateScale={p.estimateScale}
        setEstimate={p.setEstimate}
        setMilestone={p.setMilestone}
        milestoneProject={p.open.project}
        tap={p.tap}
        onReload={p.onReload}
        presence={p.presence}
      />
    );
  }
  const adding = kind === "subscriber";
  const anchor = () => live(p.open.anchor);
  const available = (): Agent[] => {
    const card = p.target.card();
    return (p.agents() ?? []).filter((agent) =>
      agent.state === "active" && agent.id !== card?.owner?.id && !card?.subscriber_ids?.includes(agent.id));
  };
  const items = (): MenuItem[] => SUBSCRIPTION_LEVELS.map((level) => ({
        id: level,
        label: p.levelLabels[level],
        kind: "radio",
        checked: p.level() === level,
      }));
  const pick = (value: string): void => {
    if (adding) {
      void p.save("subscribers", "add a subscriber", (version) =>
        p.controller.addSubscribers([value], p.levels() ? "status" : undefined, version))
        .then(() => restoreItemFocus(anchor()));
      return;
    }
    const id = p.open.subscriber;
    const level = value as SubscriptionLevel;
    if (id === undefined) {
      p.joinLevel(level);
      return;
    }
    void p.save("subscribers", "change the subscription level", (version) =>
      p.controller.setSubscriptionLevel(id, level, version))
      .then(() => restoreItemFocus(anchor()));
  };
  const close = (open: boolean): void => { if (!open) p.closed(false); };
  if (adding) {
    const members = pickerMembers(p.target);
    return <MemberPicker open anchor={anchor} returnFocus={anchor} label="Add subscriber"
      agents={available()} ready={p.agents() !== undefined} self={p.target.self} selected={[]}
      presence={p.presence} members={members} waiting={p.waiting()}
      onOpenChange={close} onPick={(id) => { if (id !== null) pick(id); }}
      emptyText="No agents to add." testid="subscriber-menu" optionTestid="subscriber-option" />;
  }
  return <Menu open waiting={p.waiting()} items={items()} anchor={anchor} returnFocus={anchor}
    label="Subscription level" autoFocus="checked" onOpenChange={close}
    onSelect={(item) => pick(item.id)} testid="subscription-level-menu" />;
}
