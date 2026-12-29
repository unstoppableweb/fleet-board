// The "New task" / "New project" form, a lazy chunk (`lazyPanel` in
// `BoardView.tsx`): only its buttons are in the first load (docs/agents/web.md,
// "Bundle budget"). It sends `create_item` through the board controller under
// one idempotency key per draft, so a double submit or a retry after a lost
// answer creates one item; a draft edited after a failure gets a new key. The
// new card comes in through the answer and the `item_created` event, merged
// once by the board store; the item panel then opens on it. A modal dialog:
// focus stays inside (Tab wraps), Escape closes it (not while a create is in
// flight), and focus goes back to what opened it. Its fields are the kit's
// (docs/design/forms.md): TextField, TextArea, Select for Status and Project,
// SelectMany for Labels and MemberPicker for Owner and Subscribers.
// Cancel shows Esc and Create shows Ctrl/⌘ Enter
// (docs/design/buttons.md, "Dialog actions").
import { HiddenDialog, wrapTab } from "../ui/Popover";
import { isComposing, keepFocusOnChange } from "../ui/layers";
import { createEffect, createMemo, createSignal, onCleanup, onMount, Show, type Accessor, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import { TextArea, TextField } from "../ui/Field";
import { Select, SelectMany, SelectTrigger, type SelectManyOption, type SelectOption } from "../ui/Select";
import { StatusGlyph } from "../ui/StatusGlyph";
import { isApiError, newIdempotencyKey } from "../api/client";
import { allowsBoardSelfJoinAfterRefusal } from "../features";
import type { Agent, ItemCard, ItemKind, Label, Status, StatusId } from "../api/types";
import type { ProjectOption } from "../store/board";
import { agentLabel } from "../store/agents";
import { redactText } from "../safeLinks";
import type { CreateDraft } from "../store/controller";
import { createItem } from "../store/boardWrites";
import { MentionField, type MentionDirectory } from "./MentionField";
import { countEdits, registerDraft } from "../navGuard";
import type { BoardCtx } from "./context";
import { lazyPanel } from "./lazy";
import { labelColor } from "./properties/model";
import "./panelStyles";
import "./sidePanelStyles";

export interface CreateItemFormProps {
  hidden?: boolean;
  readOnly: boolean;
  kind: ItemKind;
  /** The kind's columns, in board order (the Duplicate status excluded). */
  statuses: readonly Status[];
  /** The column whose "+" opened the form, if any. */
  preset?: StatusId;
  /** Labels that apply to this kind, and a label's group name. */
  labels: readonly Label[];
  groupName: (label: Label) => string | undefined;
  /** The board's projects (tasks only). */
  projects: readonly ProjectOption[];
  /** Registered agents, for the owner and subscriber pickers; undefined while loading. */
  agents: Accessor<Agent[] | undefined>;
  /** The `@` autocomplete for the description, when the daemon parses mentions. */
  directory: MentionDirectory | undefined;
  ctx: Pick<BoardCtx, "controller" | "rpc" | "self" | "slug" | "store" | "presence">;
  selfJoinAllowed: boolean;
  /** Joins the board (the view's join), so a non-member can create without leaving the form. */
  join: () => Promise<boolean>;
  onCreated: (item: ItemCard) => void;
  onCancel: () => void;
  restoreFocus: () => void;
  onUnauthorized: () => void;
}

const NOUN: Record<ItemKind, string> = { task: "task", project: "project" };
const LazyMemberPicker = lazyPanel(() => import("./properties/MemberPicker").then((m) => m.BoardMemberPicker), "the member picker");

/** The column a new item goes to by default: the preset, else the first queued one, else the first. */
export function defaultStatus(statuses: readonly Status[], preset?: StatusId): StatusId | undefined {
  if (preset !== undefined && statuses.some((status) => status.id === preset)) return preset;
  return (statuses.find((status) => status.category === "queued") ?? statuses[0])?.id;
}

export function CreateItemForm(props: CreateItemFormProps): JSX.Element {
  const noun = NOUN[props.kind];
  const ctx = props.ctx;
  const [title, setTitle] = createSignal("");
  const [description, setDescription] = createSignal("");
  const [status, setStatus] = createSignal<StatusId | undefined>(defaultStatus(props.statuses, props.preset));
  const [project, setProject] = createSignal("");
  const [labels, setLabels] = createSignal<ReadonlySet<string>>(new Set());
  const [owner, setOwner] = createSignal("");
  const [subscribers, setSubscribers] = createSignal<readonly string[]>([]);
  // Anything typed or picked asks before a move or a session switch drops the form (`navGuard.ts`).
  onCleanup(registerDraft(`the new ${noun}`, () => title().trim() !== "" || description().trim() !== "" || project() !== "" || labels().size > 0 || owner() !== "" || subscribers().length > 0));
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [grantRequired, setGrantRequired] = createSignal(false);
  const [joining, setJoining] = createSignal(false);
  const canJoin = () => props.selfJoinAllowed && !grantRequired();
  const canSubmit = () => !props.hidden && !props.readOnly && !busy() && !joining();
  const notice = () => {
    if (!props.readOnly) return error();
    return canJoin()
      ? `Join the board to create a ${noun}; your draft is kept.`
      : "Ask a board administrator for access. Your draft is kept.";
  };
  // One key per draft: the same draft retried replays the first answer.
  let key = newIdempotencyKey();
  let keyFor: string | null = null;
  let dialog: HTMLFormElement | undefined;
  let titleInput: HTMLInputElement | undefined;
  let joinButton: HTMLButtonElement | undefined;
  let closeMemberPicker: (() => void) | undefined;
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  // A form closed while its create is in flight (the view navigated away)
  // ignores the answer: it must not close a later form or open the panel.
  let alive = true;
  onMount(LazyMemberPicker.preload);
  createEffect(() => { if (!props.hidden) titleInput?.focus(); });
  createEffect(() => { if (!props.readOnly) setGrantRequired(false); });
  keepFocusOnChange(() => props.readOnly, (element) => dialog?.contains(element) === true, () =>
    props.hidden ? undefined : (joinButton?.isConnected ? joinButton : titleInput));
  // Mod+Enter creates from anywhere in the form, an open picker's menu included: that menu is
  // portaled out of the dialog, so its keys never reach the dialog's own handler (#130 review).
  // The description (the kit TextArea) submits on its own: one submit per press.
  const onModEnter = (e: KeyboardEvent): void => {
    if (props.hidden || e.key !== "Enter" || !(e.metaKey || e.ctrlKey) || e.defaultPrevented || dialog === undefined) return;
    const target = e.target;
    if (!(target instanceof Element) || (!dialog.contains(target) && target.closest("[data-ui-layer]") === null)) return;
    e.preventDefault();
    submit();
  };
  document.addEventListener("keydown", onModEnter);
  onCleanup(() => document.removeEventListener("keydown", onModEnter));
  onCleanup(() => {
    alive = false;
    if (opener?.isConnected && !opener.matches(":disabled")) opener.focus();
    else queueMicrotask(props.restoreFocus);
  });

  const agents = createMemo(() => (props.agents() ?? []).filter((agent) => agent.state !== "disabled"));
  /** The owner is never also a subscriber (the daemon refuses both). */
  const subscriberChoices = createMemo(() => agents().filter((agent) => agent.id !== owner()));
  const chosenSubscribers = (): string[] => subscribers().filter((id) => id !== owner());
  const chosenLabels = (): string[] => props.labels.filter((label) => labels().has(label.id)).map((label) => label.id);
  /** A label in a group excludes the group's others (one per group, as the daemon requires). */
  const toggleLabel = (label: Label, on: boolean): void => {
    const next = new Set(labels());
    if (on) {
      if (label.group !== undefined) for (const other of props.labels) if (other.group === label.group) next.delete(other.id);
      next.add(label.id);
    } else next.delete(label.id);
    setLabels(next);
  };
  // Every name and title is agent-written: shown with no sign-in token (`redactText`; `agentLabel` redacts).
  const statusOptions = (): SelectOption[] => props.statuses.map((option) => ({ value: option.id, label: redactText(option.name), icon: () => <StatusGlyph category={option.category} color={option.color} /> }));
  const projectOptions = (): SelectOption[] => [{ value: "", label: "No project" }, ...props.projects.map((option) => ({ value: option.id, label: redactText(`#${option.number} ${option.title}`) }))];
  const labelOptions = (): SelectManyOption[] =>
    props.labels.map((label) => {
      const group = props.groupName(label);
      const color = labelColor(label);
      // Led by its dot (docs/design/forms.md, "Property pickers"), as in the panel's labels menu.
      const icon = (): JSX.Element => <span class="prop-dot" style={color ? { "--dot": color } : undefined} aria-hidden="true" />;
      return { value: label.id, label: redactText(group ? `${group} › ${label.name}` : label.name), icon, testid: "create-label-option", data: { label: redactText(label.name) } };
    });
  const pickLabel = (id: string): void => {
    const label = props.labels.find((l) => l.id === id);
    if (label) toggleLabel(label, !labels().has(id));
  };
  const toggleSubscriber = (id: string): void => void setSubscribers(subscribers().includes(id) ? subscribers().filter((other) => other !== id) : [...subscribers(), id]);
  const memberField = (label: string, field: string, choices: Accessor<Agent[]>, selected: Accessor<readonly string[]>,
    pick: (id: string | null) => void, multiple = false): JSX.Element => (
    <SelectTrigger label={label} size="md" testid={`create-${field}`} placeholder={multiple ? "No subscribers" : undefined}
      value={selected().length === 0 && !multiple ? "Unowned" :
        choices().filter((agent) => selected().includes(agent.id)).map(agentLabel).join(", ") || undefined}
      menu={(state) => {
        createEffect(() => {
          if (!state.open) return;
          closeMemberPicker?.();
          const close = () => state.onOpenChange(false);
          closeMemberPicker = close;
          onCleanup(() => { if (closeMemberPicker === close) closeMemberPicker = undefined; });
        });
        return <Show when={state.open}>
          <LazyMemberPicker {...state} scope={{ rpc: ctx.rpc, boardId: ctx.store.board()?.id ?? ctx.slug() }} self={ctx.self}
            agents={choices()} presence={ctx.presence} selected={selected()} ready={props.agents() !== undefined}
            multiple={multiple} nobody={multiple ? undefined : "Unowned"} onPick={pick}
            optionTestid={multiple ? "create-subscriber-option" : "create-owner-option"} />
        </Show>;
      }} />
  );
  const draft = (): CreateDraft => {
    const text = description().trim();
    return {
      title: title().trim(),
      position: "top",
      ...(status() !== undefined ? { status: status() } : {}),
      ...(text !== "" ? { description: description() } : {}),
      ...(props.kind === "task" && project() !== "" ? { project: project() } : {}),
      // Only labels that still exist: one deleted meanwhile drops out.
      ...(chosenLabels().length > 0 ? { labels: chosenLabels() } : {}),
      ...(owner() !== "" ? { owner: owner() } : {}),
      ...(chosenSubscribers().length > 0 ? { subscribers: chosenSubscribers() } : {}),
    };
  };
  const submit = (): void => {
    if (!canSubmit()) return;
    const next = draft();
    if (next.title === "") {
      setError(`A ${noun} needs a title.`);
      titleInput?.focus();
      return;
    }
    const fingerprint = JSON.stringify(next);
    if (keyFor !== null && keyFor !== fingerprint) key = newIdempotencyKey();
    keyFor = fingerprint;
    setBusy(true);
    setError(null);
    void createItem(ctx.controller, next, key).then((result) => {
      if (!alive) return;
      setBusy(false);
      if (result.ok) {
        props.onCreated(result.item);
        return;
      }
      const failure = result.error;
      if (isApiError(failure) && failure.code === "unauthorized") props.onUnauthorized();
      else if (result.notMember) {
        if (props.readOnly) setGrantRequired(!allowsBoardSelfJoinAfterRefusal(props.selfJoinAllowed, failure));
      }
      // The app shows its own "not allowed" toast for every 403.
      else if (isApiError(failure) && failure.code === "forbidden") setError(`You are not allowed to create a ${noun} here.`);
      else setError(`Could not create the ${noun}: ${failure instanceof Error ? failure.message : "error"}`);
    });
  };
  const onKeyDown = (e: KeyboardEvent): void => {
    if (props.hidden) return;
    if (e.key === "Escape" && !isComposing(e)) {
      e.preventDefault();
      e.stopPropagation();
      // A create in flight finishes first (as Cancel and the backdrop wait):
      // its answer opens the new item.
      if (closeMemberPicker) closeMemberPicker();
      else if (!busy()) props.onCancel();
    } else if (e.key === "Tab" && dialog !== undefined) {
      // Focus stays in the dialog: Tab and Shift+Tab wrap around.
      wrapTab(e, dialog);
    }
  };

  return <HiddenDialog.Provider value={() => !!props.hidden}>{
    <div class="dialog-backdrop" hidden={props.hidden} inert={props.hidden} onMouseDown={(e) => e.target === e.currentTarget && !props.hidden && !busy() && props.onCancel()}>
      <form
        ref={(el) => countEdits((dialog = el))}
        class="dialog create-dialog"
        role="dialog"
        aria-modal={props.hidden ? undefined : "true"}
        aria-labelledby="create-item-title"
        data-testid="create-item"
        data-kind={props.kind}
        onSubmit={(e) => {
          e.preventDefault();
          submit();
        }}
        onKeyDown={onKeyDown}
      >
        <h2 id="create-item-title">New {noun}</h2>
        <Show when={notice()}>
          {(message) => (
            <p class="notice error" role="alert" data-testid="create-error">
              {message()}{" "}
              <Show when={props.readOnly && canJoin()}>
                <Button
                  ref={(el) => (joinButton = el)}
                  variant="primary"
                  size="sm"
                  testid="create-join"
                  disabled={busy()}
                  busy={joining()}
                  onClick={() => {
                    setJoining(true);
                    void props.join().then((joined) => {
                      if (!alive) return;
                      setJoining(false);
                      if (joined) {
                        setError(null);
                      }
                    });
                  }}
                >
                  {joining() ? "Joining…" : "Join board"}
                </Button>
              </Show>
            </p>
          )}
        </Show>
        <div class="create-body">
          <TextField
            label="Title"
            size="md"
            testid="create-title"
            maxLength={300}
            value={title()}
            onInput={setTitle}
            ref={(el) => (titleInput = el as HTMLInputElement)}
          />
          <MentionField directory={props.directory}>
            <TextArea label="Description (optional)" testid="create-description" rows={5} maxLength={65536} placeholder="Markdown" value={description()} onInput={setDescription} onSubmit={submit} />
          </MentionField>
          <div class="create-props">
            <Select label="Status" size="md" testid="create-status" options={statusOptions()} value={status() ?? ""} onChange={(value) => setStatus(value as StatusId)} />
            <Show when={props.kind === "task"}>
              <Select label="Project" size="md" testid="create-project" options={projectOptions()} value={project()} onChange={setProject} />
            </Show>
            {memberField("Owner", "owner", agents, () => owner() ? [owner()] : [], (id) => setOwner(id ?? ""))}
          </div>
          {/* Several values each: a row of their own, so the chosen names have room. */}
          <Show when={props.labels.length > 0}>
            <SelectMany label="Labels (optional)" size="md" testid="create-labels" placeholder="No labels" options={labelOptions()} values={chosenLabels()} onToggle={pickLabel} />
          </Show>
          {memberField("Subscribers (optional)", "subscribers", subscriberChoices, chosenSubscribers,
            (id) => { if (id !== null) toggleSubscriber(id); }, true)}
        </div>
        <div class="editor-actions">
          <span class="spacer" />
          <Button variant="secondary" size="sm" testid="create-cancel" shortcut="Escape" disabled={busy()} onClick={() => props.onCancel()}>
            Cancel
          </Button>
          <Button variant={props.readOnly ? "secondary" : "primary"} size="sm" type="submit" testid="create-submit" shortcut="Mod+Enter" disabled={!canSubmit()}>
            {busy() ? "Creating…" : `Create ${noun}`}
          </Button>
        </div>
      </form>
    </div>
  }</HiddenDialog.Provider>;
}

export default CreateItemForm;
