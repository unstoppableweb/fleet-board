// The task's Sub-tasks block (Linear's sub-issue
// block), a lazy chunk of the item panel: a collapsible header with a
// progress ring and done/total, the direct child tasks (`list_items
// { parent }`) ordered by status category and then by their rank in their
// column, each property edited with the earlier change pickers, and an inline "Add
// sub-task" that stays open for the next one. A new sub-task takes the
// parent's project and priority, never its labels. The rows are read again
// after any event about the parent's counters or one of its children, so the
// ring follows other sessions live.
import { createEffect, createSignal, For, on, onCleanup, Show, type JSX } from "solid-js";
import { newIdempotencyKey } from "../api/client";
import { cursorSeq, type Agent, type AgentRef, type Cursor, type EventEnvelope, type ItemCard, type Label, type Priority, type Rpc, type StatusCategory, type StatusId } from "../api/types";
import { countEdits, registerDraft } from "../navGuard";
import { redactText } from "../safeLinks";
import { readSettings, writeSettings } from "../settings";
import type { ItemController } from "../store/itemController";
import { MilestoneMap } from "../store/milestoneNames";
import { Button } from "../ui/Button";
import { ConfirmDialog } from "../ui/ConfirmDialog";
import { PriorityIcon, priorityName } from "../ui/Glyph";
import { isComposing, keepFocusOnChange, layerContains } from "../ui/layers";
import { StatusGlyph } from "../ui/StatusGlyph";
import { LabelChip, MilestoneBadge } from "./Card";
import { loadPropertyMenu } from "./properties";
import type { PresenceUi } from "./Presence";
import type { PropertyKind } from "./properties/model";
import type { PropertyTarget } from "./properties/target";
import "../styles/sub-tasks.css";

/** Children read at most (pages of `PAGE`): a parent with more shows these and says so. */
const PAGE = 100;
/** The daemon's limit on a title, in characters (`board-core` `MAX_TITLE_LEN`). */
const MAX_TITLE = 300;
const MAX_PAGES = 5;
/** Board order of the categories (done last): the rows' first key. */
const CATEGORY_ORDER: Record<string, number> = { backlog: 0, queued: 1, active: 2, review: 3, blocked: 4, done: 5, duplicate: 6 };
/** Events that can change a child row (or the set of children). */
const CHILD_EVENTS = new Set(["item_created", "item_updated", "owner_changed", "item_moved", "item_claimed", "item_released", "item_deleted", "item_board_changed", "item_counters"]);

export interface SubTasksProps {
  /** The parent task (the panel's card). */
  parent: () => ItemCard;
  /** The parent's board id and slug, and other boards' slugs. */
  boardId: string;
  slug: () => string;
  boardSlug?: (board: string) => string | undefined;
  controller: ItemController;
  track: () => void;
  rpc: Rpc;
  self: string | null;
  labelCatalog?: () => readonly Label[];
  labelsTick: () => void;
  agents: () => Agent[] | undefined;
  presence?: PresenceUi | null;
  /** The board's events (the panel's tap). */
  tap: (fn: (event: EventEnvelope) => void) => () => void;
  /** The panel's reload (after a stream reset, whose gap events are not replayed): read the rows again. */
  onReload: (fn: () => void) => () => void;
  /** A child's page (the panel's address for a task of this board). */
  href: (number: number) => string;
  frozen: () => boolean;
  blocked: () => boolean;
  notify: (text: string) => void;
  /** Loaded by "Add sub-task" (a task without sub-tasks): the add field opens at once. */
  startAdding?: boolean;
  /**
   * The parent's own counters (its card, then `item_counters` by seq): all its children, and the
   * open ones when the daemon counts them (feature `item.open_child_count`), else undefined. The
   * header's done/total and ring come from these, never from the rows read (a capped read is partial).
   */
  counts: () => { total: number; open: number | undefined };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** The ids an event is about (its item, its item_id) and the parent it names, if any. */
function eventItems(event: EventEnvelope): { ids: string[]; parents: string[] } {
  const data = isRecord(event.data) ? event.data : {};
  const ids: string[] = [];
  const parents: string[] = [];
  if (typeof data.item_id === "string") ids.push(data.item_id);
  if (typeof event.item === "string") ids.push(event.item);
  if (isRecord(data.item)) {
    if (typeof data.item.id === "string") ids.push(data.item.id);
    if (typeof data.item.parent_id === "string") parents.push(data.item.parent_id);
  }
  if (isRecord(data.from) && typeof data.from.parent_id === "string") parents.push(data.from.parent_id);
  return { ids, parents };
}

export default function SubTasks(p: SubTasksProps): JSX.Element {
  const parentId = (): string => p.parent().id;
  const [rows, setRows] = createSignal<ItemCard[]>([]);
  const [state, setState] = createSignal<"loading" | "loaded" | "failed" | "truncated">("loading");
  const [collapsed, setCollapsed] = createSignal(false);
  const [hideDone, setHideDone] = createSignal(readSettings().hideDoneSubtasks);
  let alive = true;
  onCleanup(() => (alive = false));

  // ---- Reading the children --------------------------------------------
  const milestones = new MilestoneMap();
  let reading = 0;
  const [readPending, setReadPending] = createSignal(false);
  const read = async (): Promise<void> => {
    if (p.blocked()) return;
    const ticket = (reading += 1);
    setReadPending(true);
    try {
      const found: ItemCard[] = [];
      let after: string | undefined;
      let more = false;
      for (let page = 0; page < MAX_PAGES; page += 1) {
        const result = await p.rpc("list_items", { board: p.boardId, kind: "task", parent: parentId(), limit: PAGE, ...(after === undefined ? {} : { after }) });
        if (!alive || ticket !== reading || p.blocked()) return;
        const seq = cursorSeq(result.cursor);
        for (const card of result.items) found.push(milestones.reconcile(card, seq).card);
        if (result.next === undefined) break;
        after = result.next;
        more = page === MAX_PAGES - 1;
      }
      setRows((prev) => {
        const held = new Map(prev.map((row) => [row.id, row]));
        return found.map((card) => {
          const current = held.get(card.id);
          return milestones.applyTo(current !== undefined && current.version > card.version ? current : card);
        });
      });
      setState(more ? "truncated" : "loaded");
    } catch {
      if (!alive || ticket !== reading) return;
      setState("failed");
    } finally {
      if (alive && ticket === reading) setReadPending(false);
    }
  };
  createEffect(on(p.blocked, (blocked) => {
    if (blocked) {
      reading += 1;
      milestones.clear();
      setReadPending(false);
      setRows([]);
      setState("loading");
    } else void read();
  }));
  onCleanup(p.onReload(() => {
    milestones.clear();
    void read();
  }));
  // Another session's change: read again (one read per burst of events).
  let soon: ReturnType<typeof setTimeout> | undefined;
  const readSoon = (): void => {
    clearTimeout(soon);
    soon = setTimeout(() => void read(), 120);
  };
  onCleanup(() => clearTimeout(soon));
  onCleanup(
    p.tap((event) => {
      if (event.kind === "project_milestone_created" || event.kind === "project_milestone_renamed" || event.kind === "project_milestone_deleted") {
        if (milestones.applyEvent(event) !== undefined) setRows((list) => list.map((row) => milestones.applyTo(row)));
        return;
      }
      if (!CHILD_EVENTS.has(event.kind)) return;
      const { ids, parents } = eventItems(event);
      const id = parentId();
      if (parents.includes(id) || (event.kind === "item_counters" && ids.includes(id)) || ids.some((x) => rows().some((row) => row.id === x))) readSoon();
    }),
  );

  // ---- Order, progress --------------------------------------------------
  const categoryOf = (card: ItemCard): StatusCategory | string => {
    p.track();
    return p.controller.status(card.status_id)?.category ?? card.status_category ?? "unknown";
  };
  const isDone = (card: ItemCard): boolean => categoryOf(card) === "done";
  const ordered = (): ItemCard[] =>
    [...rows()].sort((a, b) => (CATEGORY_ORDER[categoryOf(a)] ?? 9) - (CATEGORY_ORDER[categoryOf(b)] ?? 9) || (a.rank < b.rank ? -1 : a.rank > b.rank ? 1 : 0));
  const shownRows = (): ItemCard[] => (hideDone() ? ordered().filter((card) => !isDone(card)) : ordered());
  /** Done children, from the counters; undefined without the feature (no ring then, only the total). */
  const done = (): number | undefined => {
    const counts = p.counts();
    return counts.open === undefined ? undefined : Math.max(0, counts.total - counts.open);
  };
  const total = (): number => Math.max(p.counts().total, rows().length);
  const anyDone = (): boolean => rows().some(isDone);
  const toggleHideDone = (): void => {
    const next = !hideDone();
    setHideDone(next);
    writeSettings({ hideDoneSubtasks: next });
  };

  // ---- A row's pickers -------------------------------------------
  /** The row's card as this block holds it (a write's answer, then the next read). */
  const cardOf = (id: string): ItemCard | undefined => rows().find((row) => row.id === id);
  const keep = (written: ItemCard | void, cursor?: Cursor): ItemCard | void => {
    if (written === undefined) return written;
    const { card, updated } = milestones.reconcile(written, cursor === undefined ? undefined : cursorSeq(cursor));
    setRows((list) => list.map((row) => {
      const next = row.id === card.id && card.version >= row.version ? card : row;
      return updated !== undefined ? milestones.applyTo(next) : next;
    }));
    return card;
  };
  const update = (id: string, params: Record<string, unknown>, ifVersion: number): Promise<ItemCard> =>
    p.rpc("update_item", { item: id, ...params, if_version: ifVersion }, undefined, { idempotency_key: newIdempotencyKey() }).then((result) => {
      keep(result.item, result.cursor);
      return result.item;
    });
  const targets = new Map<string, PropertyTarget>();
  const targetOf = (id: string): PropertyTarget => {
    const held = targets.get(id);
    if (held !== undefined) return held;
    const ref = (): string => `${p.slug()}#${cardOf(id)?.number ?? "?"}`;
    const target: PropertyTarget = {
      id,
      kind: "task",
      card: () => cardOf(id),
      ref,
      statuses: () => {
        p.track();
        return p.controller.statuses();
      },
      labels: () => {
        p.labelsTick();
        return p.labelCatalog?.() ?? [];
      },
      boardId: p.boardId,
      slugOf: (board) => (board === p.boardId ? p.slug() : p.boardSlug?.(board)),
      rpc: p.rpc,
      self: p.self,
      unavailable: () => !alive || p.frozen(),
      notify: (text) => p.notify(redactText(text)),
      report: (error) => p.notify(redactText(`Could not change ${ref()}: ${error instanceof Error ? error.message : "error"}`)),
      refresh: () => readSoon(),
      write: {
        status: (status: StatusId, ifVersion) =>
          p.rpc("move_item", { item: id, to: { status }, if_version: ifVersion }, undefined, { idempotency_key: newIdempotencyKey() }).then((result) => keep(result.item, result.cursor)),
        priority: (level: Priority, ifVersion) => update(id, { priority: level }, ifVersion),
        owner: (owner, ifVersion, fresh) => {
          // Guarded by the owner as known (another agent's claim is taken over only in its own panel).
          const known = fresh ?? cardOf(id);
          const shown = known !== undefined && known.version >= ifVersion ? { if_owner: known.owner ? { id: known.owner.id, name: known.owner.name } : null } : {};
          return p.rpc("set_owner", { item: id, ...(owner ? { owner } : {}), ...shown, if_version: ifVersion }, undefined, { idempotency_key: newIdempotencyKey() }).then((result) => keep(result.item, result.cursor));
        },
        labels: (change, ifVersion) => update(id, { ...(change.add.length ? { add_labels: change.add } : {}), ...(change.remove.length ? { remove_labels: change.remove } : {}), ...(change.createMissing ? { create_missing: true } : {}) }, ifVersion),
        project: (project, ifVersion) => update(id, { project }, ifVersion),
        parent: (parent, ifVersion) => update(id, { parent }, ifVersion),
      },
    };
    targets.set(id, target);
    return target;
  };
  type MenuModule = Awaited<ReturnType<typeof loadPropertyMenu>>;
  const [menu, setMenu] = createSignal<{ id: string; kind: PropertyKind; anchor: HTMLElement; mod: MenuModule } | null>(null);
  let toggle: HTMLButtonElement | undefined;
  keepFocusOnChange(p.frozen, (element) => {
    const open = menu();
    return open !== null && layerContains(`[data-testid="${open.kind}-menu"]`, element);
  }, () => p.blocked() ? undefined : toggle);
  // Close the portaled picker if its row leaves or the panel is unavailable.
  createEffect(() => {
    const open = menu();
    if (p.frozen() || (open !== null && !rows().some((row) => row.id === open.id))) setMenu(null);
  });
  const openMenu = (id: string, kind: PropertyKind, anchor: HTMLElement): void => {
    if (p.frozen()) return;
    void loadPropertyMenu().then(
      (mod) => {
        if (alive && !p.frozen() && anchor.isConnected) setMenu({ id, kind, anchor, mod });
      },
      () => p.notify("Could not load the menu. Try again."),
    );
  };

  // ---- Inline add ---------------------------------------------------------
  const [adding, setAdding] = createSignal(false);
  const [title, setTitle] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  /**
   * One create as it was first sent: its title, its key and the parent's project and priority then.
   * A retry sends exactly this again, so the daemon replays it (a changed parent never makes the
   * same key carry other parameters).
   */
  type Create = { title: string; key: string; project: string | undefined; priority: Priority };
  const fresh = (title: string): Create => {
    const parent = p.parent();
    return { title, key: newIdempotencyKey(), project: parent.project_id, priority: parent.priority };
  };
  /** Pasted lines waiting for a yes, each as one create: a retry after a lost answer replays. */
  const [several, setSeveral] = createSignal<Create[] | null>(null);
  /** The typed title's create while it is not written yet (kept for a retry of the same title). */
  let typed: Create | null = null;
  let field: HTMLInputElement | undefined;
  let addButton: HTMLButtonElement | undefined;
  // A typed title, or pasted lines not created yet, ask before a close, a move or a session switch
  // drops them (`navGuard.ts`).
  onCleanup(registerDraft("a sub-task", () => (adding() && title().trim() !== "") || several() !== null));
  const focusField = (): void => queueMicrotask(() => field?.focus());
  const openAdd = (): void => {
    setCollapsed(false);
    setAdding(true);
    focusField();
  };
  const closeAdd = (): void => {
    setAdding(false);
    setTitle("");
    // A cancelled draft's create is dropped: the same title typed later is a new create.
    typed = null;
    queueMicrotask(() => (addButton?.disabled ? toggle : addButton)?.focus());
  };
  const tooLong = (line: string): boolean => [...line].length > MAX_TITLE;
  /**
   * Creates sub-tasks titled `lines`, in order, each with its key: the parent's project and
   * priority, no labels. Answers how many it created: all, or fewer when one is refused.
   */
  const create = async (creates: readonly Create[]): Promise<number> => {
    const parent = parentId();
    setBusy(true);
    let made = 0;
    try {
      for (const one of creates) {
        if (!alive || p.frozen()) break;
        await p.rpc(
          "create_item",
          { board: p.boardId, kind: "task", title: one.title, parent, ...(one.project ? { project: one.project } : {}), priority: one.priority },
          undefined,
          { idempotency_key: one.key },
        );
        made += 1;
      }
    } catch (error) {
      p.notify(redactText(`Could not add the sub-task: ${error instanceof Error ? error.message : "error"}`));
    } finally {
      setBusy(false);
      if (made > 0) readSoon();
    }
    return made;
  };
  const submit = (e?: Event): void => {
    e?.preventDefault();
    const text = title().trim();
    if (text === "" || busy() || p.frozen()) return;
    if (tooLong(text)) return p.notify(`A sub-task title is at most ${MAX_TITLE} characters.`);
    typed = typed?.title === text ? typed : fresh(text);
    const sent = typed;
    void create([sent]).then((made) => {
      // The field stays open for the next one (Linear's flow); a refused title stays, with its create.
      if (made === 1) {
        if (typed === sent) typed = null;
        setTitle("");
      }
      focusField();
    });
  };
  const onPaste = (e: ClipboardEvent): void => {
    if (busy() || p.frozen()) return;
    const lines = (e.clipboardData?.getData("text/plain") ?? "").split(/\r?\n/).map((line) => line.trim()).filter((line) => line !== "");
    if (lines.length < 2) return;
    e.preventDefault();
    // Checked before any write: a batch never stops part-way on a title the daemon refuses for length.
    if (lines.some(tooLong)) return p.notify(`A pasted line is longer than ${MAX_TITLE} characters. Shorten it, then paste again.`);
    setSeveral(lines.map(fresh));
  };
  /** Yes on the batch: it stays (with its keys) until every line is created; a refusal keeps the rest. */
  const createSeveral = (): void => {
    const batch = several();
    if (batch === null || busy() || p.frozen()) return;
    void create(batch).then((made) => {
      if (made === batch.length) {
        // A title typed before the paste stays in the field (it was not one of the lines).
        setSeveral(null);
        focusField();
        return;
      }
      p.notify(`Created ${made} of ${batch.length} sub-tasks. The other ${batch.length - made} are still here: create them again or cancel.`);
      setSeveral(batch.slice(made));
    });
  };

  if (p.startAdding === true) openAdd();

  createEffect(() => {
    // A parent that changes (a reparent, another item) reads its own children.
    parentId();
    targets.clear();
  });

  const percent = (): number => (total() === 0 ? 0 : (done() ?? 0) / total());
  const ownerName = (owner: AgentRef | undefined): string => (owner === undefined ? "No owner" : redactText(`@${owner.name}`));
  const labelsOf = (card: ItemCard): Label[] => {
    p.labelsTick();
    const catalog = p.labelCatalog?.() ?? [];
    return (card.labels ?? []).map((id) => catalog.find((label) => label.id === id)).filter((label): label is Label => label !== undefined);
  };

  const showSection = () => rows().length > 0 || state() !== "loaded" || adding();
  let section!: HTMLDivElement;
  const focusAfterRemoval = () => addButton?.disabled ? section.closest<HTMLElement>("#item-panel") ?? undefined : addButton;
  keepFocusOnChange(() => [showSection(), rows()], (element) =>
    section?.contains(element) === true && !element.closest('[data-testid="subtasks-error"]'),
    focusAfterRemoval);
  keepFocusOnChange(state, (element) =>
    (state() === "loaded" || state() === "truncated") &&
    section.contains(element) && !!element.closest('[data-testid="subtasks-error"]'),
    () => alive && !p.blocked() ? section.querySelector<HTMLElement>(".sub-task-link") ?? focusAfterRemoval() : undefined);
  return (
    <div ref={section} class="sub-tasks" classList={{ "item-section": showSection() }} role={showSection() ? "region" : undefined}
      aria-labelledby={showSection() ? "item-subtasks-head" : undefined} data-testid="subtasks-section" data-done={done()} data-total={total()}>
      <div class="section-head">
        <Show when={showSection()}><h3 id="item-subtasks-head">
          <button ref={toggle} type="button" class="sub-tasks-toggle" data-testid="subtasks-toggle" aria-expanded={!collapsed()} onClick={() => setCollapsed(!collapsed())}>
            Sub-tasks
            <Show when={total() > 0 && done() === undefined}>
              {/* Without the daemon's open count: the number of sub-tasks only (no progress is made up). */}
              <span class="muted" data-testid="subtasks-count">
                {total()}
              </span>
            </Show>
            <Show when={total() > 0 && done() !== undefined}>
              {/* The share done, as a ring (Linear's), then done/total. */}
              <svg class="sub-tasks-ring" width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
                <circle cx="7" cy="7" r="5.5" fill="none" stroke-width="2" class="sub-tasks-ring-track" />
                <circle cx="7" cy="7" r="5.5" fill="none" stroke-width="2" class="sub-tasks-ring-done" pathLength="100" stroke-dasharray={`${percent() * 100} 100`} transform="rotate(-90 7 7)" />
              </svg>
              <span class="muted" data-testid="subtasks-progress">
                {done()}/{total()}
              </span>
            </Show>
          </button>
        </h3></Show>
        <span class="spacer" />
        <Show when={anyDone()}>
          <Button variant="ghost" size="sm" testid="subtasks-hide-done" onClick={toggleHideDone}>
            {hideDone() ? "Show done" : "Hide done"}
          </Button>
        </Show>
        <Button size="sm" testid="subtasks-add" ref={(el) => (addButton = el)} disabled={p.frozen()} onClick={openAdd}>
          Add sub-task
        </Button>
      </div>
      <Show when={!collapsed()}>
        <Show when={state() === "failed"}>
          <p class="notice error" role="alert" data-testid="subtasks-error">
            Could not read the sub-tasks.{" "}
            <Button variant="link" size="sm" busy={readPending()} onClick={() => void read()}>
              Retry
            </Button>
          </p>
        </Show>
        <Show when={shownRows().length > 0}>
          <ul class="sub-tasks-rows" data-testid="subtasks-rows" aria-busy={state() === "loading"}>
            <For each={shownRows()}>
              {(card) => (
                <li class="sub-task" data-testid="subtask-row" data-ref={`#${card.number}`} data-category={categoryOf(card)}>
                  <button type="button" class="sub-task-prop" aria-label={redactText(`Status of #${card.number}: ${p.controller.statusName(card.status_id) ?? ""}. Change status`)} data-testid="subtask-status" disabled={p.frozen()} onClick={(e) => openMenu(card.id, "status", e.currentTarget)}>
                    <StatusGlyph category={categoryOf(card)} />
                  </button>
                  <a class="sub-task-link" href={p.href(card.number)} title={redactText(`#${card.number} ${card.title}`)} data-testid="subtask-link">
                    <span class="sub-task-ref">#{card.number}</span> {redactText(card.title)}
                  </a>
                  <span class="spacer" />
                  <Show when={card.milestone}>{(m) => <MilestoneBadge name={m().name} />}</Show>
                  <button type="button" class="sub-task-prop sub-task-labels" aria-label={`Labels of #${card.number}. Change labels`} data-testid="subtask-labels" disabled={p.frozen()} onClick={(e) => openMenu(card.id, "labels", e.currentTarget)}>
                    <For each={labelsOf(card)}>{(label) => <LabelChip label={label} />}</For>
                  </button>
                  <button type="button" class="sub-task-prop sub-task-owner" aria-label={redactText(`Owner of #${card.number}: ${ownerName(card.owner)}. Change owner`)} title={ownerName(card.owner)} data-testid="subtask-owner" disabled={p.frozen()} onClick={(e) => openMenu(card.id, "owner", e.currentTarget)}>
                    {card.owner === undefined ? "—" : redactText(`@${card.owner.name}`)}
                  </button>
                  <button type="button" class="sub-task-prop" aria-label={`Priority of #${card.number}: ${priorityName(card.priority)}. Change priority`} data-testid="subtask-priority" disabled={p.frozen()} onClick={(e) => openMenu(card.id, "priority", e.currentTarget)}>
                    <PriorityIcon priority={card.priority} />
                  </button>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={state() === "truncated"}>
          <p class="muted">The first {PAGE * MAX_PAGES} sub-tasks are shown.</p>
        </Show>
        <Show when={adding()}>
          {/* `data-draft`: Escape on its buttons never closes the panel under the title. */}
          <form class="sub-tasks-add" data-testid="subtasks-add-form" data-draft ref={countEdits} onSubmit={submit}>
            <input
              ref={field}
              class="ui-input"
              data-size="sm"
              data-testid="subtasks-add-title"
              aria-label="Sub-task title"
              placeholder="Sub-task title"
              maxLength={MAX_TITLE}
              value={title()}
              readOnly={busy() || p.frozen()}
              onInput={(e) => setTitle(e.currentTarget.value)}
              onPaste={(e) => onPaste(e)}
              onKeyDown={(e) => {
                if (e.key === "Escape" && !isComposing(e) && title().trim() === "") {
                  e.preventDefault();
                  e.stopPropagation();
                  closeAdd();
                }
              }}
            />
            <Button variant="ghost" size="sm" testid="subtasks-add-cancel" disabled={busy()} onClick={closeAdd}>
              Cancel
            </Button>
            <Button size="sm" type="submit" testid="subtasks-add-save" disabled={busy() || p.frozen() || title().trim() === ""}>
              Add
            </Button>
          </form>
        </Show>
      </Show>
      <Show when={menu()}>
        {(open) => {
          const was = open();
          const Menu = was.mod.default;
          return (
            <Menu
              kind={was.kind}
              target={targetOf(was.id)}
              presence={p.presence}
              anchor={() => (was.anchor.isConnected ? was.anchor : undefined)}
              returnFocus={() => (was.anchor.isConnected ? was.anchor : undefined)}
              closed={() => setMenu(null)}
            />
          );
        }}
      </Show>
      <Show when={several()}>
        {(lines) => (
          <ConfirmDialog
            open={!p.frozen()}
            title={`Create ${lines().length} sub-tasks?`}
            action="Create"
            busy={busy()}
            busyAction="Creating…"
            onConfirm={createSeveral}
            onCancel={() => {
              // Nothing more is created, and nothing pasted is lost: the lines go in the field as one title.
              const kept = lines().map((one) => one.title).join(" ");
              setSeveral(null);
              setTitle(title() === "" ? kept : `${title()} ${kept}`);
              focusField();
            }}
            testid="subtasks-several"
            actionTestid="subtasks-several-yes"
            cancelTestid="subtasks-several-cancel"
          >
            {`Each pasted line becomes a sub-task of this task, in order. They take its project and priority, not its labels.`}
          </ConfirmDialog>
        )}
      </Show>
    </div>
  );
}
