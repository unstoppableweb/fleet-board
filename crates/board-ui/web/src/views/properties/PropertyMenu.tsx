// The property pickers (lazy, loaded on first use):
// one family on P1b's Menu, the same on a card and in the item panel.
// Status (category glyphs), priority (Linear's bars, `0`–`4`), owner ("Assign
// to me", members with presence), labels (multi-select; a label group is a
// nested submenu whose labels swap; inline creation, `Group/Name` too),
// project and parent (#27's title search). Type to filter, the arrows,
// Enter, Esc; a check marks the current value(s); focus returns to the
// opener. The target (`target.ts`) defines what a pick writes.
// Names, titles and typed filters are displayed through `redactText`.
import { createEffect, createSignal, onCleanup, untrack, type Accessor, type JSX, type Setter } from "solid-js";
import { cursorSeq, type Agent, type AgentRef, type EstimateScale, type EventEnvelope, type ItemCard, type Label, type MilestoneId, type MilestoneRow, type Rpc } from "../../api/types";
import { estimateLabel, scalePoints } from "../../estimate";
import { redactText } from "../../safeLinks";
import { listAgents, agentLabel } from "../../store/agents";
import { PriorityIcon, priorityName } from "../../ui/Glyph";
import { MilestoneIcon } from "../../ui/icons";
import { StatusGlyph } from "../../ui/StatusGlyph";
import { Menu, type MenuItem, type MenuSource } from "../../ui/Menu";
import { searchItems } from "../itemSearch";
import { labelColor, labelTree, ME, NONE, parseNewLabel, PRIORITY_ORDER, toggleLabel, type PropertyKind } from "./model";
import { pick, READ, shown, type Value } from "./queue";
import { createLabel, type PropertyTarget } from "./target";

export interface PropertyMenuProps {
  kind: PropertyKind | "estimate" | "milestone";
  target: PropertyTarget;
  /** What the menu hangs from (a card, the panel's button). */
  anchor: () => Element | undefined;
  /** Where focus returns (the card, the button). */
  returnFocus: () => HTMLElement | undefined;
  closed: () => void;
  agents?: () => readonly Agent[] | undefined;
  /** A presence dot for an owner row, when the view has presence. */
  presence?: (agent: AgentRef) => JSX.Element;
  /** The daemon supports item title search (manifest feature `item.title_search`). */
  titleSearch?: boolean;
  searchable?: boolean;
  estimateScale?: () => EstimateScale | undefined;
  setEstimate?: (points: number | null) => void;
  setMilestone?: (id: MilestoneId | null, project?: string) => void;
  milestoneProject?: string;
  tap?: (fn: (event: EventEnvelope) => void) => () => void;
  onReload?: (fn: () => void) => () => void;
  saving?: boolean;
  notice?: string;
  save?: (prop: PropertyKind, send: (version: number) => Promise<unknown>) => Promise<boolean>;
}

const LABEL: Record<PropertyMenuProps["kind"], string> = {
  status: "Set status",
  estimate: "Set estimate",
  priority: "Set priority",
  owner: "Assign",
  labels: "Labels",
  project: "Set project",
  milestone: "Set milestone",
  parent: "Set parent",
};

const SEARCH: Partial<Record<PropertyMenuProps["kind"], string>> = {
  status: "Search statuses",
  owner: "Search agents",
  labels: "Search labels",
  project: "Search projects",
  milestone: "Search milestones",
  parent: "Search tasks",
};

// Card menus share one read per signed-in client. Reopen after a minute to
// refresh; retry failed reads on the next open. Panels supply their own list.
const directories = new WeakMap<Rpc, { expires: number; read: Promise<Agent[]> }>();
function cardAgents(rpc: Rpc): Promise<Agent[]> {
  const cached = directories.get(rpc);
  if (cached && performance.now() < cached.expires) return cached.read;
  const entry = {
    expires: Infinity,
    read: listAgents(rpc).then((agents) => {
      entry.expires = performance.now() + 60_000;
      return agents;
    }, (error: unknown) => {
      directories.delete(rpc);
      throw error;
    }),
  };
  directories.set(rpc, entry);
  return entry.read;
}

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
  const selected = (prop: PropertyKind): Value => p.save ? READ[prop]?.(card()) ?? null : shown(p.target, prop);
  const save = (prop: PropertyKind, send: (version: number) => Promise<unknown>, close: boolean): void => {
    void p.save?.(prop, send).then((ok) => {
      if (ok && close) p.closed();
    });
  };
  // `0`–`4` pick a priority at once (Linear's keys), on a card and in the panel; the menu's typing filter would only filter.
  if (p.kind === "priority") {
    const onDigit = (e: KeyboardEvent): void => {
      if (!/^[0-4]$/.test(e.key) || e.ctrlKey || e.metaKey || e.altKey) return;
      if (!(e.target instanceof Element && e.target.closest('[data-testid="priority-menu"]'))) return;
      e.preventDefault();
      e.stopPropagation();
      if (p.saving) return;
      const level = PRIORITY_ORDER[Number(e.key)] ?? "none";
      if (!p.save) {
        p.returnFocus()?.focus();
        p.closed();
      }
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
    if (p.save) return stored();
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
    if (p.save) return save("labels", (version) => p.target.write.labels(change, version), false);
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
    if (value === selected(prop)) return;
    const send = p.target.write[prop] as (value: Value, version: number, fresh?: ItemCard) => Promise<ItemCard | void>;
    if (p.save) return save(prop, (version) => send(value, version), true);
    void pick(p.target, prop, (version, fresh) => send(value, version, fresh), value);
  };
  /** Inline creation includes any catalog writes in the same pick. */
  const create = (query: string): void => {
    const parsed = parseNewLabel(query);
    if (parsed === null) return p.target.notify("A label name is 1 to 64 characters, without commas: Name, or Group/Name.");
    if (p.save) return save("labels", (version) => createLabel(p.target, parsed, version), true);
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
        checked: status.id === selected("status"),
        icon: () => <StatusGlyph category={status.category} color={status.color} />,
        data: { status: status.id },
        testid: "status-option",
      }));

  const priorityRows = (): MenuItem[] =>
    PRIORITY_ORDER.map((level, i) => ({
      id: level,
      label: priorityName(level),
      kind: "radio",
      checked: level === selected("priority"),
      icon: () => <PriorityIcon priority={level} />,
      shortcut: String(i),
      keywords: String(i),
      data: { priority: level },
      testid: `priority-${level}`,
    }));

  const [agentList, setAgentList] = createSignal<readonly Agent[]>();
  if (p.kind === "owner" && !p.agents) {
    let mounted = true;
    onCleanup(() => {
      mounted = false;
    });
    void cardAgents(p.target.rpc).then(
      (list) => mounted && setAgentList(list),
      () => mounted && p.target.notify("Could not load the agents. Try again."),
    );
  }
  const ownerRows = (): MenuItem[] => {
    const owner = selected("owner") ?? undefined;
    const rows: MenuItem[] = [];
    if (p.target.self !== null) rows.push({ id: ME, label: "Assign to me", shortcut: "I", group: "quick", testid: "owner-me" });
    rows.push({ id: NONE, label: "No owner", kind: "radio", checked: owner === undefined, group: "quick", testid: "owner-none" });
    const choices: AgentRef[] = (p.agents?.() ?? agentList() ?? []).filter((agent) => agent.state === "active");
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

  let searchAbort: AbortController | undefined; onCleanup(() => searchAbort?.abort());
  const itemRows =
    (which: "project" | "parent"): MenuSource =>
    async (query) => {
      searchAbort?.abort(); const { signal } = (searchAbort = new AbortController());
      const text = query.trim();
      if (text === "") return [{ id: NONE, label: which === "project" ? "No project" : "No parent", kind: "radio", get checked() { return selected(which) === null; }, testid: `${which}-none` }];
      if (!p.titleSearch) return [];
      const self = card();
      const found = await searchItems(p.target.rpc, text, {
        preferBoard: p.target.boardId,
        kind: which === "project" ? "project" : "task",
        exclude: (item) => item.id === self?.id,
        want: 20,
        maxPages: 5,
        slugOf: (id) => p.target.slugOf(id),
        signal,
      }).catch((error) => (signal.aborted ? null : Promise.reject(error)));
      if (!found) return [];
      // The daemon takes a project or a parent on the item's own board only.
      return found.items.filter((item) => item.board_id === p.target.boardId).map((item): MenuItem => ({
        id: item.id,
        label: redactText(`#${item.number} ${item.title}`),
        kind: "radio",
        get checked() { return item.id === selected(which); },
        icon: () => <StatusGlyph category={item.status_category ?? "unknown"} />,
        data: { ref: item.id },
        testid: `${which}-option`,
      }));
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

  const [milestoneList, setMilestoneList] = createSignal<readonly MilestoneRow[]>();
  const [milestoneFailed, setMilestoneFailed] = createSignal(false);
  const milestoneProject = p.kind === "milestone" ? (p.milestoneProject ?? card()?.project_id) : undefined;
  const milestoneLoading = (): boolean => p.kind === "milestone" && milestoneList() === undefined && !milestoneFailed();
  if (p.kind === "milestone" && milestoneProject) {
    let closed = false;
    let catalogSeq = -1;
    let catalogEventSeq = -1;
    let retriedEventSeq = -1;
    let catalogTicket = 0;
    let catalogAbort: AbortController | undefined;
    const loadMilestones = (reset = false): void => {
      if (closed) return;
      if (reset) {
        catalogSeq = -1;
        catalogEventSeq = -1;
        retriedEventSeq = -1;
      }
      catalogAbort?.abort();
      const abort = (catalogAbort = new AbortController());
      const ticket = (catalogTicket += 1);
      void p.target.rpc("list_project_milestones", { project: milestoneProject }, abort.signal).then(
        (result) => {
          if (closed || abort.signal.aborted || ticket !== catalogTicket || card()?.project_id !== milestoneProject) return;
          const seq = cursorSeq(result.cursor);
          if (seq < catalogSeq) return;
          catalogSeq = seq;
          setMilestoneList(result.milestones);
          setMilestoneFailed(false);
          if (catalogEventSeq > seq && retriedEventSeq < catalogEventSeq) {
            retriedEventSeq = catalogEventSeq;
            loadMilestones();
          }
        },
        () => {
          if (closed || abort.signal.aborted || ticket !== catalogTicket || card()?.project_id !== milestoneProject) return;
          setMilestoneFailed(true);
        },
      );
    };
    onCleanup(() => {
      closed = true;
      catalogAbort?.abort();
    });
    loadMilestones();
    if (p.tap) {
      onCleanup(
        p.tap((event) => {
          if (
            event.kind !== "project_milestone_created" &&
            event.kind !== "project_milestone_renamed" &&
            event.kind !== "project_milestones_reordered" &&
            event.kind !== "project_milestone_deleted"
          ) return;
          const data = typeof event.data === "object" && event.data !== null ? (event.data as Record<string, unknown>) : undefined;
          const eventProject = typeof data?.project_id === "string" ? data.project_id : event.item;
          if (eventProject !== milestoneProject || event.seq <= catalogSeq) return;
          catalogEventSeq = Math.max(catalogEventSeq, event.seq);
          if (event.kind === "project_milestone_renamed") {
            const m = typeof data?.milestone === "object" && data.milestone !== null ? (data.milestone as Record<string, unknown>) : undefined;
            if (typeof m?.id === "string" && typeof m.name === "string") {
              setMilestoneList((list) => list?.map((row) => (row.milestone.id === m.id ? { ...row, milestone: { ...row.milestone, name: m.name as string } } : row)));
            }
          } else if (event.kind === "project_milestone_deleted" && typeof data?.milestone_id === "string") {
            setMilestoneList((list) => list?.filter((row) => row.milestone.id !== data.milestone_id));
          }
          loadMilestones();
        }),
      );
    }
    if (p.onReload) onCleanup(p.onReload(() => loadMilestones(true)));
  }

  const milestoneRows = (): MenuItem[] => {
    if (milestoneLoading()) return [];
    const current = card()?.milestone;
    const rows: MenuItem[] = [{
      id: NONE,
      label: "No milestone",
      kind: "radio",
      checked: current === undefined,
      icon: () => MilestoneIcon(),
      testid: "milestone-none",
    }];
    const loaded = milestoneList() ?? [];
    for (const { milestone } of loaded) {
      rows.push({
        id: milestone.id,
        label: redactText(milestone.name),
        kind: "radio",
        checked: milestone.id === current?.id,
        icon: () => MilestoneIcon(milestone.id === current?.id),
        data: { milestone: milestone.id },
        testid: "milestone-option",
      });
    }
    if (current !== undefined && !loaded.some(({ milestone }) => milestone.id === current.id)) {
      rows.push({
        id: current.id,
        label: redactText(current.name),
        kind: "radio",
        checked: true,
        icon: () => MilestoneIcon(true),
        data: { milestone: current.id },
        testid: "milestone-option",
      });
    }
    return rows;
  };

  const items = (): MenuSource => {
    switch (p.kind) {
      case "estimate":
        return estimateRows();
      case "milestone":
        return milestoneRows();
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
      case "milestone":
        return milestoneLoading() ? undefined : p.setMilestone?.(item.id === NONE ? null : item.id, milestoneProject);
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
      waiting={p.saving}
      notice={p.notice ?? (p.kind === "milestone" && milestoneFailed() ? "Could not load milestones." : undefined)}
      stayOpen={p.save !== undefined}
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
      footer={
        p.kind === "project" || p.kind === "parent"
          ? () => (p.titleSearch ? "Type part of a title." : "Title search is not supported by this store.")
          : p.kind === "milestone" && milestoneList()?.length === 0
            ? () => "No milestones in this project yet."
            : undefined
      }
      emptyText={
        p.kind === "labels"
          ? "No labels yet: type a name to create one."
          : p.kind === "milestone" && milestoneLoading()
            ? "Loading…"
            : undefined
      }
      create={p.kind === "labels" ? { label: (query) => redactText(query.includes("/") ? `Create “${query.trim()}” (group/label)` : `Create label “${query.trim()}”`), run: create } : undefined}
      testid={`${p.kind}-menu`}
    />
  );
}
