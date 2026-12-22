// The settings page's status and label sections (part of its lazy chunk).
// Statuses: a tab per kind; create, rename, recolour, recategorise; reorder
// by drag with the pointer or the keyboard (the board's `dnd/` module over
// one list); delete with a required "move items to". The board's Duplicate
// status (`role: "duplicate"`) is protected: no delete, no new category.
// Labels: create, rename, recolour, group, applies-to, delete.
// Names are agent-written: shown with no sign-in token (`redactText`), and
// renamed from their projection (`tokenProjection.ts`).
import { createMemo, createSignal, For, onCleanup, onMount, Show, type JSX } from "solid-js";
import type { ItemKind, Label, LabelAppliesTo, Status, StatusCategory } from "../api/types";
import { attachDnd } from "../dnd/dnd";
import { STATUS_CATEGORIES } from "../filters";
import { navigationBlocked } from "../navGuard";
import { redactText } from "../safeLinks";
import { projectTokens, type Projection } from "../tokenProjection";
import { Button } from "../ui/Button";
import { uid } from "../ui/ids";
import { busyState, ColorField, Confirm, KIND_NAME, onReadOnly, Swatch, type SettingsCtx } from "./settingsKit";
import { TokenNote } from "./TokenNote";

/** Height of a status row plus its gap, as set in `board-settings-page.css`. */
const STATUS_ROW = 44;
const STATUS_KINDS = ["task", "project"] as const;
const CATEGORY_TEXT: Record<string, string> = { backlog: "Backlog", queued: "Queued", active: "Active", review: "Review", blocked: "Blocked", done: "Done" };
const PROTECTED = "The Duplicate status is protected: it cannot be deleted, and its category stays done.";

interface StatusDraft {
  name: string;
  color: string | null;
  category: StatusCategory;
  /** Renaming: the projection the name started from, whose markers a save restores. */
  shown?: Projection;
}

/** The name a draft saves: its markers back as their tokens (`tokenProjection.ts`), trimmed. */
function draftName(draft: { name: string; shown?: Projection }): string {
  return (draft.shown?.restore(draft.name) ?? draft.name).trim();
}

function StatusForm(props: {
  draft: StatusDraft;
  set: (draft: StatusDraft) => void;
  /** The held category: changing it shows the warning. */
  was?: StatusCategory;
  locked?: boolean;
  busy: boolean;
  prefix: string;
  children: JSX.Element;
}): JSX.Element {
  const noteId = uid("status-tokens");
  return (
    <>
      <div class="create-row">
        <label class="create-field">
          <span>Name</span>
          <input
            class="editor"
            data-testid={`${props.prefix}-name`}
            maxLength={80}
            aria-describedby={(props.draft.shown?.hidden ?? 0) > 0 ? noteId : undefined}
            value={props.draft.name}
            onInput={(e) => props.set({ ...props.draft, name: e.currentTarget.value })}
          />
        </label>
        <label class="create-field">
          <span>Category</span>
          <select
            data-testid={`${props.prefix}-category`}
            disabled={props.locked || props.busy}
            title={props.locked ? PROTECTED : undefined}
            value={props.draft.category}
            onChange={(e) => props.set({ ...props.draft, category: e.currentTarget.value as StatusCategory })}
          >
            <For each={STATUS_CATEGORIES}>{(category) => <option value={category}>{CATEGORY_TEXT[category]}</option>}</For>
          </select>
        </label>
        <ColorField value={props.draft.color} set={(color) => props.set({ ...props.draft, color })} disabled={props.busy} testid={`${props.prefix}-color`} />
      </div>
      <TokenNote id={noteId} hidden={props.draft.shown?.hidden ?? 0} />
      <Show when={props.locked}>
        <p class="muted">{PROTECTED}</p>
      </Show>
      <Show when={props.was !== undefined && props.draft.category !== props.was}>
        <p class="notice" role="note" data-testid="status-category-warning">
          Changing the category changes every item in this status: what <code>task next</code> offers agents, which dependencies count as done, and the done counts.
        </p>
      </Show>
      {props.children}
    </>
  );
}

export function StatusesSection(props: { ctx: SettingsCtx; tick: () => void; loadError: boolean; retry: () => void }): JSX.Element {
  const ctx = props.ctx;
  let defaultCategory: StatusCategory = "queued";
  const blank = (): StatusDraft => ({ name: "", color: null, category: defaultCategory });
  const [kind, setKind] = createSignal<ItemKind>("task");
  const [editing, setEditing] = createSignal<{ status: Status; draft: StatusDraft } | null>(null);
  const [creating, setCreating] = createSignal(blank());
  const [deleting, setDeleting] = createSignal<Status | null>(null);
  const [moveTo, setMoveTo] = createSignal("");
  onReadOnly(ctx, () => {
    setEditing(null);
    setDeleting(null);
  });
  // An open edit is unsaved only once it differs from what it opened on: its
  // name from the projection it showed (`tokenProjection.ts`), the rest from
  // the status as opened. Opening and leaving with no change asks nothing.
  const dirty = (): boolean => {
    const { name, color, category } = creating();
    if (name.trim() !== "" || color !== null || category !== defaultCategory) return true;
    const open = editing();
    return (
      open !== null &&
      (open.draft.name !== (open.draft.shown?.text ?? open.status.name) || open.draft.category !== open.status.category || open.draft.color !== (open.status.color ?? null))
    );
  };
  ctx.trackDirty("Statuses", dirty);
  const { busy, error, setError, run } = busyState();
  const [announcement, setAnnouncement] = createSignal("");
  const list = createMemo(() => {
    props.tick();
    return ctx.statuses.list(kind());
  });
  // Rows are keyed by status id, not by object: `StatusSets` hands out a new
  // object for a status on every update and every re-read (the board reload a
  // status event triggers), and a row keyed by object would be re-created,
  // dropping its focus between a focus and a keyboard lift. A row reads its
  // current status through `byId`.
  const byId = createMemo(() => new Map(list().map((status) => [status.id, status])));
  const ids = createMemo(
    () => list().map((status) => status.id),
    [],
    { equals: (a, b) => a.length === b.length && a.every((id, i) => id === b[i]) },
  );
  const loaded = (): boolean => {
    props.tick();
    return ctx.statuses.loaded(kind());
  };
  const reordering = (): boolean => {
    props.tick();
    return ctx.statuses.reordering(kind());
  };
  const reorder = (moved: string, index: number): void => {
    const current = kind();
    const order = list()
      .map((status) => status.id)
      .filter((id) => id !== moved);
    order.splice(index, 0, moved);
    const token = ctx.statuses.beginReorder(current, order);
    void run(async () => {
      const result = await ctx.write(`reorder:${current}`, "reorder_statuses", { board: ctx.board(), kind: current, order }, setError);
      if (result !== undefined && ctx.accept(result)) ctx.statuses.applySet(current, result.statuses, result.cursor);
      ctx.statuses.endReorder(current, token);
      return result !== undefined;
    });
  };

  let box: HTMLDivElement | undefined;
  onMount(() => {
    if (!box) return;
    const detach = attachDnd({
      root: box,
      row: STATUS_ROW,
      ids: () => list().map((status) => status.id),
      statuses: () => ["list"],
      canDrag: () => ctx.editable() && !busy() && !reordering(),
      drop: (id, _list, index) => reorder(id, index),
      label: (id) => redactText(list().find((status) => status.id === id)?.name ?? "status"),
      statusName: () => `${KIND_NAME[kind()]} statuses`,
      announce: setAnnouncement,
    });
    onCleanup(detach);
  });

  const save = (): void => {
    const open = editing();
    if (open === null) return;
    const { status, draft } = open;
    const name = draftName(draft);
    const params = {
      board: ctx.board(),
      kind: status.kind,
      status: status.id,
      ...(name !== status.name ? { name } : {}),
      ...(draft.category !== status.category ? { category: draft.category } : {}),
      ...(draft.color !== (status.color ?? null) ? { color: draft.color } : {}),
    };
    void run(async () => {
      const result = await ctx.write(`status:${status.id}`, "update_status", params, setError);
      if (result === undefined) return false;
      if (ctx.accept(result)) ctx.statuses.applyRow(result.status, result.cursor);
      // A change typed while the save was in flight keeps the editor open, on the saved status.
      const now = editing();
      if (now?.draft === draft) setEditing(null);
      else if (now?.status.id === status.id) setEditing({ status: result.status, draft: now.draft });
      return true;
    });
  };
  const create = (): void => {
    const draft = creating();
    const current = kind();
    const params = { board: ctx.board(), kind: current, name: draft.name.trim(), category: draft.category, ...(draft.color !== null ? { color: draft.color } : {}) };
    void run(async () => {
      const result = await ctx.write(`create:${current}`, "create_status", params, setError);
      if (result === undefined) return false;
      if (ctx.accept(result)) ctx.statuses.applyRow(result.status, result.cursor);
      // Only the draft that was sent is cleared: one typed meanwhile stays.
      if (creating() === draft) {
        defaultCategory = draft.category;
        setCreating(blank());
      }
      return true;
    });
  };
  const remove = (): void => {
    const status = deleting();
    const to = list().find((s) => s.id === moveTo());
    if (status === null || to === undefined) return;
    void run(async () => {
      const result = await ctx.write(`delete:${status.id}`, "delete_status", { board: ctx.board(), kind: status.kind, status: status.id, move_to: to.id }, setError);
      if (result === undefined) return false;
      if (ctx.accept(result)) ctx.statuses.applyDeleted(status.kind, status.id, result.cursor);
      setDeleting(null);
      ctx.notify(redactText(`Deleted the status “${status.name}”${result.moved > 0 ? `; ${result.moved} item(s) moved to “${to.name}”` : ""}.`));
      return true;
    });
  };
  /** Where a deleted status's items may go: another status of the kind, never the Duplicate one (it needs a mark). */
  const destinations = (): Status[] => list().filter((s) => s.id !== deleting()?.id && s.role !== "duplicate");

  const selectKind = (next: ItemKind, tab: HTMLButtonElement): void => {
    if (next === kind()) return;
    const select = (): void => {
      if (!tab.isConnected) return;
      setKind(next);
      setEditing(null);
      defaultCategory = "queued";
      setCreating(blank());
      setError(null);
      tab.focus({ preventScroll: true });
    };
    if (dirty()) {
      tab.parentElement?.querySelector<HTMLButtonElement>('[aria-selected="true"]')?.focus({ preventScroll: true });
      if (navigationBlocked(location.hash, select)) return;
    }
    select();
  };

  return (
    <section class="settings-section" data-testid="settings-statuses" aria-labelledby="statuses-title">
      <h3 id="statuses-title">Statuses</h3>
      <div
        class="settings-tabs"
        role="tablist"
        aria-label="Status set"
        onKeyDown={(e) => {
          if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
          const key = e.key;
          if (key !== "ArrowLeft" && key !== "ArrowRight" && key !== "Home" && key !== "End") return;
          e.preventDefault();
          const next = key === "Home" ? "task" : key === "End" ? "project" : kind() === "task" ? "project" : "task";
          const tab = e.currentTarget.querySelector<HTMLButtonElement>(`[data-kind="${next}"]`);
          if (tab) selectKind(next, tab);
        }}
      >
        <For each={STATUS_KINDS}>
          {(k) => (
            <button
              type="button"
              role="tab"
              id={`status-tab-${k}`}
              data-testid="status-tab"
              data-kind={k}
              aria-selected={kind() === k}
              aria-controls="statuses-panel"
              tabindex={kind() === k ? 0 : -1}
              onClick={(e) => selectKind(k, e.currentTarget)}
            >
              {KIND_NAME[k]}
            </button>
          )}
        </For>
      </div>
      <div class="settings-group" id="statuses-panel" role="tabpanel" aria-labelledby={`status-tab-${kind()}`} data-kind={kind()}>
        <p class="settings-form muted">
          Columns in board order. Categories drive <code>task next</code>, dependencies and what counts as done, for agents and the board alike.
          <Show when={ctx.editable()}> Drag to reorder, or focus a status, press Shift+Space, use the arrow keys and press Space again.</Show>
        </p>
        <Show when={props.loadError}>
          <p class="notice error" role="alert" data-testid="statuses-load-error">
            Could not load the statuses.{" "}
            <button type="button" class="tool" onClick={() => props.retry()}>
              Retry
            </button>
          </p>
        </Show>
        <Show when={!loaded() && !props.loadError}>
          <p class="settings-form muted">Loading…</p>
        </Show>
        <div class="status-box" ref={box}>
          <div data-status="list">
            <div data-scroll>
              <ol class="status-list" data-space data-testid="status-list" aria-busy={reordering()}>
                <For each={ids()}>
                  {(id, index) => {
                    // The status as held now; the last one seen while the row is being removed.
                    let last = byId().get(id) as Status;
                    const status = (): Status => {
                      const held = byId().get(id);
                      if (held !== undefined) last = held;
                      return last;
                    };
                    return (
                    <li
                      class="status-row"
                      data-task={status().id}
                      data-testid="status-row"
                      data-name={redactText(status().name)}
                      data-category={status().category}
                      data-role={status().role}
                      tabindex={ctx.editable() ? 0 : undefined}
                      aria-label={redactText(`${status().name}, ${CATEGORY_TEXT[status().category] ?? status().category}, position ${index() + 1} of ${list().length}`)}
                    >
                      <Show when={ctx.editable()}>
                        <span class="drag-handle" aria-hidden="true">
                          ⠿
                        </span>
                      </Show>
                      <Swatch color={status().color} />
                      <span class="status-name">{redactText(status().name)}</span>
                      <span class="status-chip" data-category={status().category}>
                        {CATEGORY_TEXT[status().category] ?? status().category}
                      </span>
                      <Show when={status().role === "duplicate"}>
                        <span class="role-chip" title={PROTECTED} data-testid="status-protected">
                          protected
                        </span>
                      </Show>
                      <span class="spacer" />
                      <Show when={ctx.editable()}>
                        <Button
                          variant="ghost"
                          size="sm"
                          testid="status-edit"
                          disabled={busy()}
                          onClick={() => {
                            const shown = projectTokens(status().name);
                            setEditing({ status: status(), draft: { name: shown.text, shown, color: status().color ?? null, category: status().category } });
                          }}
                        >
                          Edit
                        </Button>
                        <Show when={status().role !== "duplicate"}>
                          <Button
                            variant="ghost-destructive"
                            size="sm"
                            testid="status-delete"
                            disabled={busy()}
                            onClick={() => {
                              setMoveTo("");
                              setError(null);
                              setDeleting(status());
                            }}
                          >
                            Delete
                          </Button>
                        </Show>
                      </Show>
                    </li>
                    );
                  }}
                </For>
              </ol>
            </div>
          </div>
        </div>
        <Show when={error() !== null && deleting() === null}>
          <p class="notice error" role="alert" data-testid="statuses-error">
            {redactText(error() ?? "")}
          </p>
        </Show>
        <Show when={editing()}>
          {(open) => (
            <form
              class="settings-form"
              data-testid="status-edit-form"
              aria-label={redactText(`Edit the status ${open().status.name}`)}
              onSubmit={(e) => {
                e.preventDefault();
                save();
              }}
            >
              <h4>Edit “{redactText(open().status.name)}”</h4>
              <StatusForm
                draft={open().draft}
                set={(draft) => setEditing({ status: open().status, draft })}
                was={open().status.category}
                locked={open().status.role === "duplicate"}
                busy={busy()}
                prefix="status-edit"
              >
                <div class="editor-actions">
                  <span class="spacer" />
                  <button type="button" class="tool" disabled={busy()} onClick={() => setEditing(null)}>
                    Cancel
                  </button>
                  <button type="submit" class="primary" data-testid="status-save" disabled={busy() || !ctx.editable()}>
                    Save
                  </button>
                </div>
              </StatusForm>
            </form>
          )}
        </Show>
        <Show when={ctx.editable()}>
          <form
            class="settings-form"
            data-testid="status-create-form"
            aria-label="New status"
            onSubmit={(e) => {
              e.preventDefault();
              create();
            }}
          >
            <h4>New {kind() === "task" ? "task" : "project"} status</h4>
            <StatusForm draft={creating()} set={setCreating} busy={busy()} prefix="status-new">
              <div class="editor-actions">
                <span class="muted">Added after the last status.</span>
                <span class="spacer" />
                <button type="submit" class="primary" data-testid="status-create" disabled={busy() || creating().name.trim() === ""}>
                  Add status
                </button>
              </div>
            </StatusForm>
          </form>
        </Show>
      </div>
      <div class="sr-only" aria-live="assertive">
        {announcement()}
      </div>
      <Show when={deleting()}>
        {(status) => (
          <Confirm title={redactText(`Delete the status “${status().name}”?`)} ok="Delete status" ready={moveTo() !== ""} busy={busy()} error={error()} confirm={remove} cancel={() => setDeleting(null)}>
            <p>Its items move to the status you choose. Their history keeps the old name.</p>
            <label class="create-field">
              <span>Move its items to</span>
              <select data-testid="status-move-to" required value={moveTo()} onChange={(e) => setMoveTo(e.currentTarget.value)}>
                <option value="">Choose a status</option>
                <For each={destinations()}>{(s) => <option value={s.id}>{redactText(s.name)}</option>}</For>
              </select>
            </label>
          </Confirm>
        )}
      </Show>
    </section>
  );
}

const APPLIES: Record<Exclude<LabelAppliesTo, "unknown">, string> = { any: "Tasks and projects", task: "Tasks only", project: "Projects only" };

interface LabelDraft {
  name: string;
  color: string | null;
  group: string;
  applies: Exclude<LabelAppliesTo, "unknown">;
  /** Renaming: the projection the name started from, whose markers a save restores. */
  shown?: Projection;
}

function LabelForm(props: { draft: LabelDraft; set: (draft: LabelDraft) => void; self?: string; groups: readonly Label[]; busy: boolean; prefix: string; children: JSX.Element }): JSX.Element {
  const noteId = uid("label-tokens");
  return (
    <>
      <div class="create-row">
        <label class="create-field">
          <span>Name</span>
          <input
            class="editor"
            data-testid={`${props.prefix}-name`}
            maxLength={64}
            aria-describedby={(props.draft.shown?.hidden ?? 0) > 0 ? noteId : undefined}
            value={props.draft.name}
            onInput={(e) => props.set({ ...props.draft, name: e.currentTarget.value })}
          />
        </label>
        <label class="create-field">
          <span>Group</span>
          <select data-testid={`${props.prefix}-group`} disabled={props.busy} value={props.draft.group} onChange={(e) => props.set({ ...props.draft, group: e.currentTarget.value })}>
            <option value="">No group</option>
            <For each={props.groups.filter((label) => label.id !== props.self)}>{(label) => <option value={label.id}>{redactText(label.name)}</option>}</For>
          </select>
        </label>
        <label class="create-field">
          <span>Applies to</span>
          <select
            data-testid={`${props.prefix}-applies`}
            disabled={props.busy}
            value={props.draft.applies}
            onChange={(e) => props.set({ ...props.draft, applies: e.currentTarget.value as LabelDraft["applies"] })}
          >
            <For each={Object.keys(APPLIES) as LabelDraft["applies"][]}>{(value) => <option value={value}>{APPLIES[value]}</option>}</For>
          </select>
        </label>
        <ColorField value={props.draft.color} set={(color) => props.set({ ...props.draft, color })} disabled={props.busy} testid={`${props.prefix}-color`} />
      </div>
      <TokenNote id={noteId} hidden={props.draft.shown?.hidden ?? 0} />
      {props.children}
    </>
  );
}

export function LabelsSection(props: { ctx: SettingsCtx }): JSX.Element {
  const ctx = props.ctx;
  const blank = (): LabelDraft => ({ name: "", color: null, group: "", applies: "any" });
  const [editing, setEditing] = createSignal<{ label: Label; draft: LabelDraft } | null>(null);
  const [creating, setCreating] = createSignal<LabelDraft>(blank());
  const [deleting, setDeleting] = createSignal<Label | null>(null);
  onReadOnly(ctx, () => {
    setEditing(null);
    setDeleting(null);
  });
  // As for statuses: an open edit is unsaved only once it differs from what it opened on.
  ctx.trackDirty("Labels", () => {
    const open = editing();
    const changed =
      open !== null &&
      (open.draft.name !== (open.draft.shown?.text ?? open.label.name) ||
        open.draft.color !== (open.label.color ?? null) ||
        open.draft.group !== (open.label.group ?? "") ||
        open.draft.applies !== (open.label.applies_to === "unknown" ? "any" : open.label.applies_to));
    return changed || creating().name.trim() !== "";
  });
  const { busy, error, setError, run } = busyState();
  const groupName = (label: Label): string | undefined => (label.group === undefined ? undefined : ctx.store.label(label.group)?.name);
  /** By name, each group's labels right after it. */
  const sortKey = (label: Label): string => (groupName(label) ?? label.name).toLowerCase() + (label.group === undefined ? "" : `\u0000${label.name.toLowerCase()}`);
  const labels = createMemo(() => {
    ctx.view.labels();
    return ctx.store.labels().slice().sort((a, b) => (sortKey(a) < sortKey(b) ? -1 : 1));
  });
  /** A label group is a label outside any group (groups are one level deep). */
  const groups = (): Label[] => labels().filter((label) => label.group === undefined);
  const save = (): void => {
    const open = editing();
    if (open === null) return;
    const { label, draft } = open;
    const name = draftName(draft);
    const params = {
      board: ctx.board(),
      label: label.id,
      ...(name !== label.name ? { name } : {}),
      ...(draft.color !== (label.color ?? null) ? { color: draft.color } : {}),
      ...(draft.group !== (label.group ?? "") ? { group: draft.group === "" ? null : draft.group } : {}),
      ...(draft.applies !== label.applies_to ? { applies_to: draft.applies } : {}),
    };
    void run(async () => {
      const result = await ctx.write(`label:${label.id}`, "update_label", params, setError);
      if (result === undefined) return;
      if (ctx.accept(result)) ctx.store.applyLabel(result.label);
      // A change typed while the save was in flight keeps the editor open, on the saved label.
      const now = editing();
      if (now?.draft === draft) setEditing(null);
      else if (now?.label.id === label.id) setEditing({ label: result.label, draft: now.draft });
    });
  };
  const create = (): void => {
    const draft = creating();
    const params = {
      board: ctx.board(),
      name: draft.name.trim(),
      applies_to: draft.applies,
      ...(draft.color !== null ? { color: draft.color } : {}),
      ...(draft.group !== "" ? { group: draft.group } : {}),
    };
    void run(async () => {
      const result = await ctx.write("create-label", "create_label", params, setError);
      if (result === undefined) return;
      if (ctx.accept(result)) ctx.store.applyLabel(result.label);
      // Only the draft that was sent is cleared: one typed meanwhile stays.
      if (creating() === draft) setCreating(blank());
    });
  };
  const remove = (): void => {
    const label = deleting();
    if (label === null) return;
    void run(async () => {
      const result = await ctx.write(`delete-label:${label.id}`, "delete_label", { board: ctx.board(), label: label.id }, setError);
      if (result === undefined) return;
      if (ctx.accept(result)) ctx.store.dropLabel(label.id);
      setDeleting(null);
    });
  };

  return (
    <section class="settings-section" data-testid="settings-labels" aria-labelledby="labels-title">
      <h3 id="labels-title">Labels</h3>
      <p class="muted">Agents set and filter labels by name. A label in a group excludes the group's other labels on an item.</p>
      <div class="settings-group">
        <Show when={labels().length > 0} fallback={<p class="settings-form muted">This board has no labels yet.</p>}>
          <ul class="settings-list" data-testid="label-list">
            <For each={labels()}>
              {(label) => (
                <li class="settings-row" data-testid="label-row" data-name={redactText(label.name)} data-group={redactText(groupName(label) ?? "") || undefined} data-applies={label.applies_to}>
                  <Swatch color={label.color} />
                  <span class="status-name">{redactText(groupName(label) ? `${groupName(label)} › ${label.name}` : label.name)}</span>
                  <Show when={label.applies_to === "task" || label.applies_to === "project"}>
                    <span class="role-chip">{label.applies_to === "task" ? "tasks" : "projects"}</span>
                  </Show>
                  <span class="spacer" />
                  <Show when={ctx.editable()}>
                    <Button
                      variant="ghost"
                      size="sm"
                      testid="label-edit"
                      disabled={busy()}
                      onClick={() => {
                        const shown = projectTokens(label.name);
                        setEditing({
                          label,
                          draft: { name: shown.text, shown, color: label.color ?? null, group: label.group ?? "", applies: label.applies_to === "unknown" ? "any" : label.applies_to },
                        });
                      }}
                    >
                      Edit
                    </Button>
                    <Button
                      variant="ghost-destructive"
                      size="sm"
                      testid="label-delete"
                      disabled={busy()}
                      onClick={() => {
                        setError(null);
                        setDeleting(label);
                      }}
                    >
                      Delete
                    </Button>
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={error() !== null && deleting() === null}>
          <p class="notice error" role="alert" data-testid="labels-error">
            {redactText(error() ?? "")}
          </p>
        </Show>
        <Show when={editing()}>
          {(open) => (
            <form
              class="settings-form"
              data-testid="label-edit-form"
              aria-label={redactText(`Edit the label ${open().label.name}`)}
              onSubmit={(e) => {
                e.preventDefault();
                save();
              }}
            >
              <h4>Edit “{redactText(open().label.name)}”</h4>
              <LabelForm draft={open().draft} set={(draft) => setEditing({ label: open().label, draft })} self={open().label.id} groups={groups()} busy={busy()} prefix="label-edit">
                <div class="editor-actions">
                  <span class="spacer" />
                  <button type="button" class="tool" disabled={busy()} onClick={() => setEditing(null)}>
                    Cancel
                  </button>
                  <button type="submit" class="primary" data-testid="label-save" disabled={busy() || !ctx.editable()}>
                    Save
                  </button>
                </div>
              </LabelForm>
            </form>
          )}
        </Show>
        <Show when={ctx.editable()}>
          <form
            class="settings-form"
            data-testid="label-create-form"
            aria-label="New label"
            onSubmit={(e) => {
              e.preventDefault();
              create();
            }}
          >
            <h4>New label</h4>
            <LabelForm draft={creating()} set={setCreating} groups={groups()} busy={busy()} prefix="label-new">
              <div class="editor-actions">
                <span class="spacer" />
                <button type="submit" class="primary" data-testid="label-create" disabled={busy() || creating().name.trim() === ""}>
                  Add label
                </button>
              </div>
            </LabelForm>
          </form>
        </Show>
      </div>
      <Show when={deleting()}>
        {(label) => (
          <Confirm title={redactText(`Delete the label “${label().name}”?`)} ok="Delete label" busy={busy()} error={error()} confirm={remove} cancel={() => setDeleting(null)}>
            <p>It is removed from every task and project that carries it. History keeps the name.</p>
          </Confirm>
        )}
      </Show>
    </section>
  );
}
