// The property pickers (lazy, loaded on first use):
// one family on P1b's Menu, the same on a card and in the item panel.
// Status (category glyphs), priority (Linear's bars, `0`–`4`), owner ("Assign
// to me", members with presence), labels (multi-select; a label group is a
// nested submenu whose labels swap; inline creation, `Group/Name` too),
// project and parent (#27's title search). Type to filter, the arrows,
// Enter, Esc; a check marks the current value(s); focus returns to the
// opener. What a pick writes is the target's (`target.ts`), sent through the
// item's write queue (`queue.ts`). Every text an agent or the user wrote
// (names, titles, the typed filter) is shown redacted (`redactText`), in
// attributes too: an access link or a token in it never reaches the page.
import { createEffect, createSignal, onCleanup, untrack, type Accessor, type JSX, type Setter } from "solid-js";
import type { Agent, AgentRef, EstimateScale, ItemCard, Label } from "../../api/types";
import { estimateLabel, scalePoints } from "../../estimate";
import { redactText } from "../../safeLinks";
import { listAgents, agentLabel } from "../../store/agents";
import { PriorityIcon, priorityName } from "../../ui/Glyph";
import { StatusGlyph } from "../../ui/StatusGlyph";
import { Menu, type MenuItem, type MenuSource } from "../../ui/Menu";
import { searchItems } from "../itemSearch";
import "../../styles/properties.css";
import { labelColor, labelTree, ME, NONE, parseNewLabel, PRIORITY_ORDER, toggleLabel, type PropertyKind } from "./model";
import { pick, shown, type Value } from "./queue";
import { createLabel, type PropertyTarget } from "./target";

export interface PropertyMenuProps {
  kind: PropertyKind | "estimate";
  target: PropertyTarget;
  /** What the menu hangs from (a card, the panel's button). */
  anchor: () => Element | undefined;
  /** Where focus returns (the card, the button). */
  returnFocus: () => HTMLElement | undefined;
  closed: () => void;
  /** A presence dot for an owner row, when the view has presence. */
  presence?: (agent: AgentRef) => JSX.Element;
  /** The daemon supports item title search (manifest feature `item.title_search`). */
  titleSearch?: boolean;
  searchable?: boolean;
  estimateScale?: () => EstimateScale | undefined;
  setEstimate?: (points: number | null) => void;
}

const LABEL: Record<PropertyMenuProps["kind"], string> = {
  status: "Set status",
  estimate: "Set estimate",
  priority: "Set priority",
  owner: "Assign",
  labels: "Labels",
  project: "Set project",
  parent: "Set parent",
};

const SEARCH: Partial<Record<PropertyMenuProps["kind"], string>> = {
  status: "Search statuses",
  owner: "Search agents",
  labels: "Search labels",
  project: "Search projects",
  parent: "Search tasks",
};

// The board's agents, read once per page and shared by every owner menu.
let agents: Promise<Agent[]> | undefined;
let agentsRead: Agent[] | undefined;

type Intent = { want: boolean; answered: boolean };
/** Per item, shared by every opening of its labels menu: the label picks not yet seen on the item. */
const labelState = new Map<string, { pending: Accessor<ReadonlyMap<string, Intent>>; setPending: Setter<ReadonlyMap<string, Intent>> }>();
function labelStateOf(item: string): { pending: Accessor<ReadonlyMap<string, Intent>>; setPending: Setter<ReadonlyMap<string, Intent>> } {
  let state = labelState.get(item);
  if (state === undefined) {
    const [pending, setPending] = createSignal<ReadonlyMap<string, Intent>>(new Map());
    state = { pending, setPending };
    labelState.set(item, state);
  }
  return state;
}

/** A label's color as its dot. */
function labelDot(label: Label): () => JSX.Element {
  const color = labelColor(label);
  return () => <span class="prop-dot" style={color ? { "--dot": color } : undefined} aria-hidden="true" />;
}

export default function PropertyMenu(p: PropertyMenuProps): JSX.Element {
  const card = (): ItemCard | undefined => p.target.card();
  // `0`–`4` pick a priority at once (Linear's keys), on a card and in the panel; the menu's typing filter would only filter.
  if (p.kind === "priority") {
    const onDigit = (e: KeyboardEvent): void => {
      if (!/^[0-4]$/.test(e.key) || e.ctrlKey || e.metaKey || e.altKey) return;
      if (!(e.target instanceof Element && e.target.closest('[data-testid="priority-menu"]'))) return;
      e.preventDefault();
      e.stopPropagation();
      const level = PRIORITY_ORDER[Number(e.key)] ?? "none";
      p.returnFocus()?.focus();
      p.closed();
      choose("priority", level);
    };
    document.addEventListener("keydown", onDigit, true);
    onCleanup(() => document.removeEventListener("keydown", onDigit, true));
  }
  /**
   * Label picks not yet seen on the item: shown checked (or not) at once, and
   * the base of the next pick, so a second click while the first write is in
   * flight undoes it rather than repeating it. An entry leaves when the item
   * agrees, when its write fails, or at the item's next change after its
   * write answered (another session changed it meanwhile: the item wins).
   */
  const { pending, setPending } = labelStateOf(p.target.id);
  const stored = (): readonly string[] => card()?.labels ?? [];
  const applied = (): readonly string[] => {
    const on = new Set(stored());
    for (const [id, { want }] of pending()) {
      if (want) on.add(id);
      else on.delete(id);
    }
    return [...on];
  };
  const settle = (keep: (id: string, entry: Intent, has: boolean) => boolean): void => {
    const now = new Set(stored());
    const next = new Map([...pending()].filter(([id, entry]) => keep(id, entry, now.has(id))));
    if (next.size !== pending().size) setPending(next);
  };
  // On each change of the item (not of the picks themselves).
  createEffect(() => {
    card();
    untrack(() => settle((_, entry, has) => has !== entry.want && !entry.answered));
  });
  const pickLabel = (label: Label): void => {
    const change = toggleLabel(applied(), label);
    const want = change.add.length > 0;
    const next = new Map(pending());
    // A group's label swaps out its siblings (the daemon does it): shown so at once.
    const swapped = want && label.group !== undefined ? p.target.labels().filter((other) => other.group === label.group && other.id !== label.id && applied().includes(other.id)) : [];
    // Each entry this pick records, settled on its own when the write answers, unless a later pick replaced it.
    const mine = new Map<string, Intent>([[label.id, { want, answered: false }], ...swapped.map((other): [string, Intent] => [other.id, { want: false, answered: false }])]);
    for (const [id, entry] of mine) next.set(id, entry);
    setPending(next);
    void pick(p.target, "labels", (version, fresh) => p.target.write.labels(change, version, fresh)).then((ok) => {
      const rest = new Map(pending());
      const now = new Set(stored());
      for (const [id, entry] of mine) {
        if (rest.get(id) !== entry) continue;
        // Failed: the item's own state shows again. Written: kept until the item shows it (or changes otherwise).
        if (!ok || now.has(id) === entry.want) rest.delete(id);
        else rest.set(id, { want: entry.want, answered: true });
      }
      setPending(rest);
    });
  };

  /** A one-value pick: sent unless it is the value shown (the latest pick the item does not show yet counts). */
  type One = "status" | "priority" | "owner" | "project" | "parent";
  const choose = (prop: One, value: Value): void => {
    if (value === shown(p.target, prop)) return;
    const send = p.target.write[prop] as (value: Value, version: number, fresh?: ItemCard) => Promise<ItemCard | void>;
    void pick(p.target, prop, (version, fresh) => send(value, version, fresh), value);
  };
  /** Inline creation: one write in the item's queue from the pick, its catalog writes included. */
  const create = (query: string): void => {
    const parsed = parseNewLabel(query);
    if (parsed === null) return p.target.notify("A label name is 1 to 64 characters, without commas: Name, or Group/Name.");
    void pick(p.target, "labels", (version, fresh) => createLabel(p.target, parsed, version, fresh));
  };

  const statusRows = (): MenuItem[] =>
    p.target
      .statuses()
      .filter((status) => status.kind === p.target.kind)
      .map((status) => ({
        id: status.id,
        label: redactText(status.name),
        kind: "radio",
        checked: status.id === shown(p.target, "status"),
        icon: () => <StatusGlyph category={status.category} color={status.color} />,
        data: { status: status.id },
        testid: "status-option",
      }));

  const priorityRows = (): MenuItem[] =>
    PRIORITY_ORDER.map((level, i) => ({
      id: level,
      label: priorityName(level),
      kind: "radio",
      checked: level === shown(p.target, "priority"),
      icon: () => <PriorityIcon priority={level} />,
      shortcut: String(i),
      keywords: String(i),
      data: { priority: level },
      testid: `priority-${level}`,
    }));

  // The owner menu opens at once with its quick rows; the agents join when read (once per page),
  // as rows that follow the item live.
  const [agentList, setAgentList] = createSignal<readonly Agent[] | undefined>(agentsRead);
  if (p.kind === "owner" && agentsRead === undefined) {
    let mounted = true;
    onCleanup(() => {
      mounted = false;
    });
    agents ??= listAgents(p.target.rpc).then(
      (list) => (agentsRead = list),
      (error: unknown) => {
        agents = undefined;
        throw error;
      },
    );
    agents.then(
      (list) => mounted && setAgentList(list),
      () => mounted && p.target.notify("Could not load the agents. Try again."),
    );
  }
  const ownerRows = (): MenuItem[] => {
    const owner = shown(p.target, "owner") ?? undefined;
    const rows: MenuItem[] = [];
    if (p.target.self !== null) rows.push({ id: ME, label: "Assign to me", shortcut: "I", group: "quick", testid: "owner-me" });
    rows.push({ id: NONE, label: "No owner", kind: "radio", checked: owner === undefined, group: "quick", testid: "owner-none" });
    const choices: AgentRef[] = (agentList() ?? []).filter((agent) => agent.state === "active");
    const held = card()?.owner;
    if (held && held.id === owner && !choices.some((agent) => agent.id === owner)) choices.push(held);
    for (const agent of choices) {
      rows.push({
        id: agent.id,
        label: redactText(agentLabel(agent)),
        keywords: agent.name,
        kind: "radio",
        checked: agent.id === owner,
        group: "agents",
        icon: p.presence ? () => p.presence?.(agent) : undefined,
        data: { agent: agent.id },
        testid: "owner-option",
      });
    }
    return rows;
  };

  const labelRows = (): MenuItem[] => {
    const kind = p.target.kind === "project" ? "project" : "task";
    const { loose, groups } = labelTree(p.target.labels(), kind);
    const on = applied();
    const rows: MenuItem[] = loose.map((label) => ({
      id: label.id,
      label: redactText(label.name),
      kind: "checkbox",
      checked: on.includes(label.id),
      icon: labelDot(label),
      data: { label: redactText(label.name) },
      testid: "label-option",
    }));
    for (const { group, children } of groups) {
      const chosen = children.find((child) => on.includes(child.id));
      rows.push({
        id: group.id,
        label: redactText(group.name),
        count: chosen ? redactText(chosen.name) : undefined,
        keywords: children.map((child) => child.name).join(" "),
        group: "groups",
        icon: labelDot(group),
        data: { group: redactText(group.name) },
        testid: "label-group",
        // One label of a group at a time: picking another swaps it in. The group label
        // itself, applied directly (by an agent), shows first so it can be removed.
        submenu: [
          ...(on.includes(group.id) ? [{ id: group.id, label: redactText(group.name), kind: "checkbox" as const, checked: true, icon: labelDot(group), data: { label: redactText(group.name) }, testid: "label-option" }] : []),
          ...children.map(
            (child): MenuItem => ({
              id: child.id,
              label: redactText(child.name),
              kind: "radio",
              checked: on.includes(child.id),
              icon: labelDot(child),
              data: { label: redactText(child.name) },
              testid: "label-option",
            }),
          ),
        ],
      });
    }
    return rows;
  };

  const itemRows =
    (which: "project" | "parent"): MenuSource =>
    async (query) => {
      const current = shown(p.target, which);
      const none: MenuItem = { id: NONE, label: which === "project" ? "No project" : "No parent", kind: "radio", checked: current === null, group: "none", testid: `${which}-none` };
      const text = query.trim();
      if (text === "" || !p.titleSearch) return [none];
      const self = card();
      const found = await searchItems(p.target.rpc, text, {
        preferBoard: p.target.boardId,
        kind: which === "project" ? "project" : "task",
        exclude: (item) => item.id === self?.id,
        want: 20,
        maxPages: 5,
        slugOf: (id) => p.target.slugOf(id),
      });
      return [
        none,
        // The daemon takes a project or a parent on the item's own board only.
        ...found.items
          .filter((item) => item.board_id === p.target.boardId)
          .map(
            (item): MenuItem => ({
              id: item.id,
              label: redactText(`#${item.number} ${item.title}`),
              kind: "radio",
              checked: item.id === current,
              group: "items",
              icon: () => <StatusGlyph category={item.status_category ?? "unknown"} />,
              data: { ref: item.id },
              testid: `${which}-option`,
            }),
          ),
      ];
    };

  const estimateRows = (): MenuItem[] => {
    const current = card()?.estimate;
    const scale = p.estimateScale?.();
    const points = scalePoints(scale);
    const offScale = current !== undefined && !points.includes(current);
    const choices = offScale ? [null, current, ...points] : [null, ...points];
    return choices.map((point) => ({
      id: point === null ? NONE : String(point), kind: "radio", checked: point === (current ?? null),
      disabled: offScale && point === current,
      label: point === null ? "No estimate" : offScale && point === current ? `${point} (off the scale)` : estimateLabel(scale, point),
    }));
  };

  const items = (): MenuSource => {
    switch (p.kind) {
      case "estimate":
        return estimateRows();
      case "status":
        return statusRows();
      case "priority":
        return priorityRows();
      case "owner":
        return ownerRows();
      case "labels":
        return labelRows();
      case "project":
      case "parent":
        return itemRows(p.kind);
    }
  };

  const select = (item: MenuItem): void | "keep" => {
    switch (p.kind) {
      case "estimate":
        return p.setEstimate?.(item.id === NONE ? null : Number(item.id));
      case "labels": {
        const label = p.target.labels().find((l) => l.id === item.id);
        if (label) pickLabel(label);
        // Labels are several: the menu stays open for the next pick.
        return "keep";
      }
      case "owner":
        return choose("owner", item.id === ME ? p.target.self : item.id === NONE ? null : item.id);
      default:
        return choose(p.kind, item.id === NONE ? null : item.id);
    }
  };

  return (
    <Menu
      open
      onOpenChange={(open) => {
        if (!open) p.closed();
      }}
      anchor={p.anchor}
      placement="bottom-start"
      items={items()}
      label={LABEL[p.kind]}
      searchLabel={p.searchable ? SEARCH[p.kind] : undefined}
      autoFocus={p.kind === "project" || p.kind === "parent" ? "first" : "checked"}
      returnFocus={p.returnFocus}
      onSelect={select}
      // The "none" row is always there, so `emptyText` never shows for these two: the hint is the footer.
      footer={p.kind === "project" || p.kind === "parent" ? () => (p.titleSearch ? "Type part of a title." : "Title search is not supported by this store.") : undefined}
      emptyText={p.kind === "labels" ? "No labels yet: type a name to create one." : undefined}
      create={p.kind === "labels" ? { label: (query) => redactText(query.includes("/") ? `Create “${query.trim()}” (group/label)` : `Create label “${query.trim()}”`), run: create } : undefined}
      testid={`${p.kind}-menu`}
    />
  );
}
