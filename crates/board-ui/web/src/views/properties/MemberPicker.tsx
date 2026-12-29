import type { JSX } from "solid-js";
import type { Agent, AgentRef } from "../../api/types";
import { redactText } from "../../safeLinks";
import { agentLabel } from "../../store/agents";
import { Menu, type MenuItem, type MenuProps } from "../../ui/Menu";
import { isTypingTarget } from "../../ui/shortcuts";
import { PresenceDot, type PresenceUi } from "../Presence";
import { initials } from "../SignedIn";
import { NONE } from "./model";
import { pickerMembers } from "./target";

interface Props extends Pick<MenuProps, "open" | "anchor" | "returnFocus" | "label" | "testid"
  | "onOpenChange" | "waiting" | "notice" | "stayOpen" | "emptyText" | "multiple"> {
  agents: readonly (AgentRef & Pick<Agent, "display_name">)[];
  ready: boolean;
  self: string | null;
  assignSelf?: boolean;
  nobody?: string;
  selected?: readonly string[];
  presence?: PresenceUi | null;
  members: () => ReadonlySet<string> | undefined;
  optionTestid: string;
  onPick(id: string | null): void | "keep";
}

/** Rich rows for the options the caller already offers. */
export function MemberPicker(p: Props): JSX.Element {
  const options = (): MenuItem[] => {
    const row = (agent: Props["agents"][number]): MenuItem => {
      const me = agent.id === p.self;
      const name = agentLabel(agent);
      const label = me ? `${p.assignSelf ? "Assign to me" : "Me"} · ${name}` : name;
      return {
        id: agent.id, label, title: label, keywords: agent.name,
        kind: p.multiple ? "checkbox" : p.selected ? "radio" : undefined, checked: p.selected?.includes(agent.id),
        shortcut: me && p.assignSelf ? "I" : undefined,
        testid: me && p.assignSelf ? "owner-me" : p.optionTestid, data: { agent: agent.id },
        count: p.members()?.has(agent.id) === false ? "Not a member" : undefined,
        icon: () => <>
          <span class="signed-in-initials" data-testid="member-picker-avatar" aria-hidden="true">{initials(redactText(agent.display_name || agent.name))}</span>
          <PresenceDot ui={p.presence ?? null} agent={agent} />
        </>,
      };
    };
    const me = p.agents.find((agent) => agent.id === p.self);
    const items = p.agents.filter((agent) => agent.id !== p.self).map(row);
    if (p.nobody) items.unshift({ id: NONE, label: p.nobody, kind: "radio", checked: !p.selected?.length, testid: "owner-none" });
    if (me) items.unshift(row(me));
    else if (p.assignSelf && p.self !== null) items.unshift({
      id: p.self, label: "Assign to me", shortcut: "I", kind: "radio", checked: p.selected?.includes(p.self),
      testid: "owner-me", data: { agent: p.self },
    });
    return items;
  };
  return <Menu {...p} items={options()} searchLabel="Search agents" pinSearch pinSearchReady={p.ready && p.agents.length !== 0}
    autoFocus="checked" onSelect={(item) => p.onPick(item.id === NONE ? null : item.id)} />;
}

/** Read membership only for menus that annotate choices by board. */
export function BoardMemberPicker(p: Omit<Props, "members"> & { scope?: Parameters<typeof pickerMembers>[0] }): JSX.Element {
  if (isTypingTarget(document.activeElement)) {
    queueMicrotask(() => p.onOpenChange(false));
    return null;
  }
  const members = p.scope ? pickerMembers(p.scope) : () => undefined;
  return <MemberPicker {...p} members={members} />;
}
