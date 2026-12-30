// The board settings page (`#/b/<slug>/settings`), a lazy chunk: only the
// header's gear and the route are in the first load (docs/agents/web.md,
// "Board settings"). It renders inside the task view, sharing its controller
// and stream: the board, its labels and the viewer's role come from the board
// store; both kinds' statuses from `store/statuses.ts` and the members from
// `store/members.ts`, both fed by the view's stream. Admins edit; anyone else
// sees it read-only. Every write carries an idempotency key. Laid out like
// Linear's team settings: a section nav on the left, one section at a time,
// the danger zone at the end of General.
import { createEffect, createMemo, createResource, createSignal, For, Match, onCleanup, Show, Switch, type Accessor, type JSX, type Setter } from "solid-js";
import { reloadOnAccessEnd } from "../accessEnd";
import { Button } from "../ui/Button";
import { SelectTrigger } from "../ui/Select";
import { aliasError, AliasList, ALIAS_RELEASE_FEATURE } from "../store/aliases";
import { errorCode, errorReason, newIdempotencyKey, type ApiClient } from "../api/client";
import { allowsBoardSelfJoin, boardMembershipGuidance, hasDeleteBoard } from "../features";
import { ADMIN_REQUIRED, cursorSeq, cursorStoreId, ITEM_ESTIMATE_FEATURE, type Agent, type Board, type BoardRole, type EventEnvelope, type Member, type ParamsOf } from "../api/types";
import { scaleOf } from "../estimate";
import { countEdits, navigateAnyway, navigationBlocked, noteEdit, registerDraft, relocate } from "../navGuard";
import { boardHash, parseRoute, settingsHash } from "../route";
import type { BoardController } from "../store/controller";
import { agentLabel, listAgents } from "../store/agents";
import { MembersList } from "../store/members";
import { StatusSets } from "../store/statuses";
import { redactText, tokenTableSettled } from "../safeLinks";
import { projectTokens, type Projection } from "../tokenProjection";
import type { Appearance } from "../ui/IconColorPicker";
import { uid } from "../ui/ids";
import { FOCUSABLE, isComposing } from "../ui/layers";
import { boardMark } from "./BoardMark";
import { InstructionsText } from "./BoardView";
import { saveInstructions } from "../store/boardWrites";
import { lazyPanel } from "./lazy";
import type { TaskRefScope } from "./ItemPanel";
import { TokenNote } from "./TokenNote";
import type { View } from "./bridge";
import { DeliveryMark } from "./DeliveryMark";
import { memberStatus, presenceOrder } from "./Members";
import { PresenceDot, type PresenceUi } from "./Presence";
import { LabelsSection, StatusesSection } from "./SettingsCatalog";
import { busyState, Confirm, onReadOnly, READ_ONLY, ROLE_UNKNOWN, type SettingsCtx } from "./settingsKit";
import "./panelStyles";
import "../styles/board-settings-page.css";

export interface AppearanceEditor {
  open(opener: HTMLElement): void;
  preview: Accessor<Appearance>;
}

export interface BoardSettingsProps {
  refs: TaskRefScope;
  /** The route's settings section, or null outside settings. An unknown section shows General. */
  section: Accessor<string | null>;
  /** Registers the header shortcut while General is mounted. */
  setOpenAppearance: Setter<AppearanceEditor | undefined>;
  hidden?: boolean;
  client: ApiClient;
  controller: BoardController;
  view: View;
  presence: PresenceUi | null;
  /** Subscribes to the board stream's events; returns the unsubscribe. */
  tap: (fn: (event: EventEnvelope) => void) => () => void;
  /** Subscribes to the board view's reloads; returns the unsubscribe. */
  onReload: (fn: () => void) => () => void;
  notify: (text: string) => void;
  onUnauthorized: () => void;
}

/**
 * The instructions editor (moved here from the header's panel): a textarea
 * saved with `update_board { instructions }`, guarded by
 * `if_instructions_version` where the daemon offers it (else the board is
 * read first). When the instructions moved past the version the editor
 * started from, it shows the newer text and keeps the draft; saving again
 * replaces it. The draft starts from the text's projection
 * (`tokenProjection.ts`): each sign-in token shows as a
 * `‹token hidden N›` marker, and a save puts each marker left back as its
 * token.
 */
function InstructionsEditor(props: {
  board: Board;
  controller: BoardController;
  /** Whether the viewer may still save (not demoted meanwhile). */
  editable: Accessor<boolean>;
  /** The daemon announces `board.instructions_edit`: the save is one guarded write. */
  guarded: boolean;
  track: SettingsCtx["trackDirty"];
  done: () => void;
  fail: (error: unknown, mark: number) => void;
}): JSX.Element {
  const shown = projectTokens(props.board.instructions, true);
  const noteId = uid("instructions-tokens");
  const [draft, setDraft] = createSignal(shown.text);
  const [base, setBase] = createSignal(props.board.instructions_version);
  const [busy, setBusy] = createSignal(false);
  const [conflict, setConflict] = createSignal<{ version: number; text: string } | null>(null);
  // Unsaved means changed from the text the editor opened with, not from the
  // live board: an agent's append while nothing was typed leaves nothing to
  // lose. The draft never takes newer text in (a
  // conflict only shows it), so neither does this; a save closes the editor.
  // It compares with the projection the editor opened on, so opening on
  // hidden tokens is no change.
  props.track("Instructions", () => draft() !== shown.text);
  const save = (): void => {
    if (busy() || !props.editable()) return;
    const mark = props.controller.store.membershipMark;
    setBusy(true);
    saveInstructions(props.controller, shown.restore(draft()), base(), props.guarded).then(
      (result) => {
        setBusy(false);
        if (result.ok) {
          props.done();
          return;
        }
        setConflict({ version: result.version, text: result.text });
        // Saving again replaces the newer text: the user has now seen it.
        setBase(result.version);
      },
      (error: unknown) => {
        setBusy(false);
        props.fail(error, mark);
      },
    );
  };
  return (
    <div class="instructions-editor settings-form">
      <Show when={conflict()}>
        {(newer) => (
          <div class="notice error conflict" role="alert" data-testid="instructions-conflict">
            <p>
              The instructions changed meanwhile (version {newer().version}). The newer text is below; your draft is kept. Save again to replace it.
            </p>
            <InstructionsText text={newer().text} />
          </div>
        )}
      </Show>
      <Show when={!conflict() && props.board.instructions_version !== base()}>
        <p class="notice" role="status" data-testid="instructions-newer">
          Newer instructions (version {props.board.instructions_version}) arrived while you were editing.
        </p>
      </Show>
      <textarea
        class="editor"
        data-testid="instructions-editor"
        aria-label="Instructions (markdown)"
        aria-describedby={shown.hidden > 0 ? noteId : undefined}
        rows={16}
        maxLength={65536}
        value={draft()}
        onInput={(e) => setDraft(e.currentTarget.value)}
      />
      <TokenNote id={noteId} hidden={shown.hidden} />
      <div class="editor-actions">
        <span class="muted">Markdown. Members are notified of the new version.</span>
        <span class="spacer" />
        <Button variant="secondary" size="sm" testid="instructions-cancel" disabled={busy()} onClick={() => props.done()}>
          Cancel
        </Button>
        <Button variant="primary" size="sm" testid="instructions-save" disabled={busy() || !props.editable()} onClick={save}>
          {busy() ? "Saving…" : "Save"}
        </Button>
      </div>
    </div>
  );
}

/** The estimate scales a board admin can pick, in order, with their names. */
const ESTIMATE_SCALES = ["off", "exponential", "fibonacci", "linear", "tshirt"] as const;
type Scale = (typeof ESTIMATE_SCALES)[number];
const SCALE_NAMES: Record<Scale, string> = {
  off: "Off",
  exponential: "Exponential (1, 2, 4, 8, 16)",
  fibonacci: "Fibonacci (1, 2, 3, 5, 8)",
  linear: "Linear (1, 2, 3, 4, 5)",
  tshirt: "T-shirt (XS, S, M, L, XL)",
};

const Picker = lazyPanel(() => import("../ui/IconColorPicker").then((module) => module.default), "icons");
const sameAppearance = (a: Appearance, b: Appearance) => a.icon === b.icon && a.color === b.color;
const canSetAppearance = (features: readonly string[] = []) =>
  features.includes("board.appearance") && features.includes("board.appearance_guard");

function General(props: { ctx: SettingsCtx; board: Accessor<Board>; client: ApiClient; estimates: boolean; openAppearance: boolean; setOpenAppearance: BoardSettingsProps["setOpenAppearance"] }): JSX.Element {
  const ctx = props.ctx;
  // A field left untouched follows the board (a rename by someone else shows at once).
  const [name, setName] = createSignal<string | null>(null);
  const [description, setDescription] = createSignal<string | null>(null);
  const [policy, setPolicy] = createSignal<"any" | "owner" | null>(null);
  /** The estimate scale draft (`item.estimate`); null follows the board. */
  const [scale, setScale] = createSignal<Scale | null>(null);
  const [slug, setSlug] = createSignal("");
  const [confirming, setConfirming] = createSignal(false);
  const { busy: saving, error, setError, run } = busyState();
  const rename = busyState();
  const busy = () => saving() || rename.busy();
  const [saved, setSaved] = createSignal(false);
  const [draft, setDraft] = createSignal<{ base: Appearance; patch: Appearance }>();
  const [anchor, setAnchor] = createSignal<HTMLElement>();
  const [hexError, setHexError] = createSignal(false);
  let appearanceTrigger: HTMLButtonElement;
  let saveButton: HTMLButtonElement;
  let saveIncludedAppearance = false;
  const offered = canSetAppearance(props.client.manifest?.features);
  const { store } = ctx;
  const readyToSave = () => {
    ctx.view.board();
    return ctx.editable() && store.membershipConfirmed && !store.outOfSync && !store.reloading;
  };
  const mayEdit = () => offered && readyToSave() && store.admin === true;
  const canOpen = () => !busy() && mayEdit();
  const closePicker = () => setAnchor(undefined);
  const discardAppearance = () => setDraft(undefined);
  const cancelAppearance = () => {
    discardAppearance();
    if (saveIncludedAppearance) setError(null);
  };
  onReadOnly(ctx, () => {
    setConfirming(false);
    closePicker();
    discardAppearance();
  });
  const openPicker = (opener: HTMLElement) => {
    if (anchor() || !canOpen()) return false;
    opener.focus();
    setAnchor(opener);
    return true;
  };
  const currentAppearance = (): Appearance => {
    const { icon, color } = props.board();
    return { icon, color };
  };
  const shownAppearance = (): Appearance => {
    const edit = draft();
    return edit ? { ...currentAppearance(), ...edit.patch } : props.board();
  };
  props.setOpenAppearance({ open: openPicker, preview: shownAppearance });
  onCleanup(() => {
    discardAppearance();
    props.setOpenAppearance(undefined);
  });
  createEffect(() => {
    if (props.openAppearance && openPicker(appearanceTrigger)) relocate(settingsHash(props.board().slug, "general"));
  });
  const conflict = () => !busy() && !!draft() && !sameAppearance(draft()!.base, props.board());
  const pickAppearance = (patch: Appearance) => {
    if (!canOpen()) return;
    const edit = draft();
    const current = currentAppearance();
    const next = { ...edit?.patch, ...patch };
    // The picker is portaled outside the settings form's edit listeners.
    noteEdit();
    setSaved(false);
    const preview = setDraft(sameAppearance(current, { ...current, ...next }) ? undefined : { base: edit?.base ?? current, patch: next });
    return () => { if (draft() === preview && !ctx.lost()) setDraft(edit); };
  };
  const held = (): "any" | "owner" => (props.board().move_policy === "owner" ? "owner" : "any");
  const heldScale = (): Scale => scaleOf(props.board().estimate_scale) as Scale;
  // The name and description as the fields show them (`tokenProjection.ts`):
  // a sign-in token as a marker. A typed draft keeps the projection it
  // started from, whose markers it restores.
  const nameShown = createMemo(() => projectTokens(props.board().name));
  const descriptionShown = createMemo(() => projectTokens(props.board().description ?? ""));
  let nameFrom: Projection = nameShown();
  let descriptionFrom: Projection = descriptionShown();
  const nameNote = uid("name-tokens");
  const descriptionNote = uid("description-tokens");
  const changes = (): { name?: string; description?: string; move_policy?: "any" | "owner"; estimate_scale?: Scale } => {
    const b = props.board();
    const typedName = name();
    const typedDescription = description();
    const n = typedName === null ? undefined : nameFrom.restore(typedName).trim();
    const d = typedDescription === null ? null : descriptionFrom.restore(typedDescription);
    const p = policy();
    const e = scale();
    return {
      ...(n !== undefined && n !== b.name ? { name: n } : {}),
      ...(d !== null && d !== (b.description ?? "") ? { description: d } : {}),
      ...(p !== null && p !== held() ? { move_policy: p } : {}),
      ...(e !== null && e !== heldScale() ? { estimate_scale: e } : {}),
    };
  };
  const newSlug = (): string => slug().trim().toLowerCase();
  const dirty = () => !!draft() || Object.keys(changes()).length > 0;
  ctx.trackDirty("General", () => dirty() || (newSlug() !== "" && newSlug() !== props.board().slug),
    discardAppearance);
  const send = (action: string, params: Omit<ParamsOf<"update_board">, "board">, appearance?: ReturnType<typeof draft>): Promise<boolean> =>
    (action === "slug" ? rename.run : run)(async () => {
      const reportError = action === "slug" ? rename.setError : setError;
      if (action === "general") saveIncludedAppearance = !!appearance;
      setSaved(false);
      const sentTimeline = store.timeline;
      const liveDraft = () => draft() === appearance && sentTimeline === store.timeline && !ctx.lost();
      let mismatch: string | undefined;
      const result = await ctx.write(action, "update_board", { board: ctx.board(), ...params }, (message, error) => {
        if (appearance && errorReason(error) === "board_appearance_mismatch") mismatch = message;
        else reportError(message);
      }, appearance ? () => liveDraft() && mayEdit() : undefined);
      if (mismatch && liveDraft()) {
        const current = await props.client.rpc("get_board", { board: ctx.board() }).catch(() => undefined);
        if (!liveDraft()) return false;
        if (current && cursorStoreId(current.cursor) === store.storeId) store.applyBoard(current.board);
        if (sameAppearance(appearance!.base, props.board())) setError(mismatch);
      }
      if (result === undefined || result.board.id !== props.board().id || !ctx.accept(result)) return result !== undefined && !appearance;
      store.applyBoard(result.board);
      if (appearance && draft() === appearance) discardAppearance();
      ctx.statuses.applySet("task", result.task_statuses, result.cursor);
      ctx.statuses.applySet("project", result.project_statuses, result.cursor);
      return true;
    });
  const save = (overwrite = false): void => {
    if (hexError()) return;
    const appearance = draft();
    if (busy() || !readyToSave() || (appearance && (!mayEdit() || (conflict() && !overwrite)))) return;
    const params: Omit<ParamsOf<"update_board">, "board"> = changes();
    if (appearance) {
      for (const field of ["icon", "color"] as const) {
        if (field in appearance.patch) params[field] = appearance.patch[field] ?? null;
      }
      params.if_appearance = currentAppearance();
    }
    if (Object.keys(params).length === 0) return;
    const sent = { name: name(), description: description(), policy: policy(), scale: scale() };
    void send("general", params, appearance).then((ok) => {
      if (!ok) return;
      // Only the drafts that were sent follow the board again: an edit typed
      // while the save was in flight stays (and Save stays offered for it).
      if (name() === sent.name) setName(null);
      if (description() === sent.description) setDescription(null);
      if (policy() === sent.policy) setPolicy(null);
      if (scale() === sent.scale) setScale(null);
      setSaved(true);
    });
  };
  return (
    <section class="settings-section" data-testid="settings-general" aria-labelledby="general-title">
      <h3 id="general-title">General</h3>
      <form
        class="settings-group"
        onSubmit={(e) => {
          e.preventDefault();
          save();
        }}
      >
        <div class="settings-field">
          <label for={nameNote + "-field"}>Name</label>
          <div>
            <input
              id={nameNote + "-field"}
              class="editor"
              data-testid="general-name"
              maxLength={80}
              disabled={!ctx.editable()}
              aria-describedby={(name() === null ? nameShown() : nameFrom).hidden > 0 ? nameNote : undefined}
              value={name() ?? nameShown().text}
              onInput={(e) => {
                if (name() === null) nameFrom = nameShown();
                setName(e.currentTarget.value);
              }}
            />
            <TokenNote id={nameNote} hidden={(name() === null ? nameShown() : nameFrom).hidden} />
          </div>
        </div>
        <div class="settings-field">
          <label for={descriptionNote + "-field"}>Description</label>
          <div>
            <textarea
              id={descriptionNote + "-field"}
              class="editor"
              data-testid="general-description"
              rows={3}
              maxLength={4096}
              disabled={!ctx.editable()}
              aria-describedby={(description() === null ? descriptionShown() : descriptionFrom).hidden > 0 ? descriptionNote : undefined}
              value={description() ?? descriptionShown().text}
              onInput={(e) => {
                if (description() === null) descriptionFrom = descriptionShown();
                setDescription(e.currentTarget.value);
              }}
            />
            <TokenNote id={descriptionNote} hidden={(description() === null ? descriptionShown() : descriptionFrom).hidden} />
          </div>
        </div>
        <label class="settings-field settings-field-wide">
          <span>
            Card moves
            <span class="muted">Applies to agents and humans alike: a refused move tells the agent who owns the card.</span>
          </span>
          <select data-testid="general-move-policy" disabled={!ctx.editable()} value={policy() ?? held()} onChange={(e) => setPolicy(e.currentTarget.value === "owner" ? "owner" : "any")}>
            <option value="any">Any member can move and release cards</option>
            <option value="owner">Only a card's owner and admins</option>
          </select>
        </label>
        <Show when={props.estimates}>
          <label class="settings-field settings-field-wide">
            <span>
              Estimates
              <span class="muted">A scale change keeps every estimate; an estimate off the new scale shows its points.</span>
            </span>
            <select data-testid="general-estimate-scale" disabled={!ctx.editable()} value={scale() ?? heldScale()} onChange={(e) => setScale(e.currentTarget.value as Scale)}>
              <For each={ESTIMATE_SCALES}>{(option) => <option value={option}>{SCALE_NAMES[option]}</option>}</For>
            </select>
          </label>
        </Show>
        <div class="settings-field">
          <div>
            <span class="settings-label">Icon and color</span>
            <Show when={draft()}>
              <span class="muted" role="status" data-testid="general-unsaved">Not saved</span>
            </Show>
          </div>
          <div class="editor-actions">
            {boardMark({ id: props.board().id, ...shownAppearance() }, 20)}
            <Show when={anchor() || mayEdit()}>
              <Button ref={(element) => { appearanceTrigger = element; }} size="sm" aria-label="Change icon and color" aria-haspopup="dialog"
                aria-expanded={!!anchor()} disabled={!canOpen()} onClick={() => anchor() ? closePicker() : openPicker(appearanceTrigger)}>
                Change
              </Button>
              <Show when={anchor()} keyed>
                {(opener) => {
                  const events = new AbortController();
                  const { signal } = events;
                  document.addEventListener("pointerdown", (event) => {
                    if (saveButton?.disabled && event.target instanceof Node && saveButton.contains(event.target)) {
                      event.preventDefault();
                      event.stopImmediatePropagation();
                    }
                  }, { capture: true, signal });
                  document.addEventListener("focusin", ({ target }) => {
                    if (target instanceof Element && target !== opener && !target.closest(".appearance-picker,.lazy-error")) closePicker();
                  }, { signal });
                  opener.addEventListener("blur", ({ relatedTarget }) => { if (!relatedTarget) closePicker(); }, { signal });
                  document.addEventListener("keydown", (event) => {
                    if (event.defaultPrevented || event.key !== "Escape" || isComposing(event)) return;
                    event.preventDefault();
                    closePicker();
                    opener.focus();
                  }, { signal });
                  onCleanup(() => events.abort());
                  return <Picker value={shownAppearance()} anchor={opener} placement={opener === appearanceTrigger ? "bottom-end" : undefined}
                    onInvalid={setHexError}
                    fallback={props.board().id} busy={!canOpen()} onPick={pickAppearance} onClose={closePicker} />;
                }}
              </Show>
            </Show>
          </div>
        </div>
        <Show when={conflict()}>
          <p class="settings-form" role="alert">The board icon or color changed.</p>
        </Show>
        <Show when={ctx.editable()}>
          <div class="settings-form editor-actions">
            <Show when={!draft() && (dirty() || saved())}>
              <span class="muted" role="status" data-testid={dirty() ? "general-unsaved" : "general-saved"}>
                {dirty() ? "Not saved" : "Saved."}
              </span>
            </Show>
            <span class="spacer" />
            <Show when={!conflict()} fallback={<>
              <Button size="sm" disabled={busy()} onClick={cancelAppearance}>Use current</Button>
              <Button ref={(el) => { saveButton = el; }} variant="primary" size="sm" disabled={hexError() || !canOpen()} onClick={() => save(true)}>Save mine</Button>
            </>}>
              <Show when={draft()}>
                <Button size="sm" disabled={busy()} onClick={() => { cancelAppearance(); appearanceTrigger?.focus(); }}>Discard icon and color edits</Button>
              </Show>
              <Button ref={(el) => { saveButton = el; }} variant="primary" size="sm" type="submit" testid="general-save" disabled={busy() || hexError() || !readyToSave() || !dirty()}>
                {busy() ? "Saving…" : "Save"}
              </Button>
            </Show>
          </div>
        </Show>
        <Show when={error() !== null && !confirming()}>
          <p class="notice error" role="alert" data-testid="general-error">
            {redactText(error() ?? "")}
          </p>
        </Show>
      </form>
      <div class="settings-group" data-testid="general-slug">
        <div class="settings-field">
          <div>
            <span class="settings-label">Slug</span> <code data-testid="general-slug-current">{props.board().slug}</code>
            <p class="muted">Agents and the CLI name the board by its slug, in links and in item references like {props.board().slug}#12.</p>
          </div>
          <Show when={ctx.editable()}>
            <div class="editor-actions">
              <input class="editor" data-testid="slug-input" aria-label="New slug" placeholder="new-slug" maxLength={40} spellcheck={false} value={slug()} onInput={(e) => setSlug(e.currentTarget.value)} />
              <Button variant="secondary" size="sm" testid="slug-rename" disabled={busy() || newSlug() === "" || newSlug() === props.board().slug} onClick={() => {
                  rename.setError(null);
                  setConfirming(true);
                }}>
                Rename…
              </Button>
            </div>
          </Show>
        </div>
      </div>
      <Show when={confirming()}>
        <Confirm
          title={`Rename the slug to “${newSlug()}”?`}
          ok="Rename slug"
          typed={newSlug()}
          busy={busy()}
          error={rename.error()}
          cancel={() => setConfirming(false)}
          confirm={() =>
            void send("slug", { slug: newSlug() }).then((ok) => {
              if (!ok) return;
              setConfirming(false);
              setSlug("");
              ctx.notify(`The board's slug is now “${props.board().slug}”.`);
            })
          }
        >
          <Show
            when={ctx.aliases}
            fallback={
              <p>
                Links and CLI references that use <code>{props.board().slug}</code> stop resolving: board addresses like this page's, <code>board</code> commands naming it, and
                references such as <code>{props.board().slug}#12</code> in descriptions, comments and agent messages. Agents and scripts must use the new slug.
              </p>
            }
          >
            <p data-testid="slug-rename-alias">
              Old links and references keep working: addresses, <code>board</code> commands and references such as <code>{props.board().slug}#12</code> still reach this board.
              What changes: the board is shown and listed as <code>{newSlug()}</code>, and <code>{props.board().slug}</code> stays reserved for it, so no other board can take
              it while this one exists. Ask agents and scripts to switch to the new slug.
            </p>
          </Show>
        </Confirm>
      </Show>
    </section>
  );
}

function Instructions(props: { ctx: SettingsCtx; board: Accessor<Board>; controller: BoardController; guarded: boolean; onUnauthorized: () => void; refs: TaskRefScope }): JSX.Element {
  const [editing, setEditing] = createSignal(false);
  onReadOnly(props.ctx, () => setEditing(false));
  const stale = createMemo(() => {
    props.ctx.view.board();
    return props.ctx.store.instructionsStale();
  });
  return (
    <section class="settings-section" data-testid="settings-instructions" aria-labelledby="instructions-settings-title">
      <h3 id="instructions-settings-title">Instructions</h3>
      <p class="muted">Agents read these when they join the board, and every member is notified of a new version.</p>
      <div class="settings-group">
        <p class="settings-form muted" data-testid="instructions-version">
          Version {props.board().instructions_version}
        </p>
        <Show
          when={editing()}
          fallback={
            <div class="settings-form">
              <InstructionsText text={props.board().instructions} refs={props.refs} />
              <Show when={props.ctx.editable()}>
                <div class="editor-actions">
                  <span class="spacer" />
                  <Button variant="secondary" size="sm" testid="settings-instructions-edit" disabled={stale()} onClick={() => setEditing(true)}>
                    {stale() ? "Updating…" : "Edit"}
                  </Button>
                </div>
              </Show>
            </div>
          }
        >
          <InstructionsEditor
            board={props.board()}
            controller={props.controller}
            editable={props.ctx.editable}
            guarded={props.guarded}
            track={props.ctx.trackDirty}
            done={() => setEditing(false)}
            fail={(e, mark) => {
              if (errorCode(e) === "unauthorized") return props.onUnauthorized();
              if (errorCode(e) === "forbidden") {
                props.controller.refusedNotAdmin(mark);
                setEditing(false);
                return;
              }
              if (errorCode(e) === "conflict" && errorReason(e) === "not_a_member") {
                props.controller.refusedNotMember(mark);
                setEditing(false);
                props.ctx.notify(boardMembershipGuidance("Join this board to edit its instructions.", props.ctx.selfJoinAllowed, e));
                return;
              }
              props.ctx.notify(`Could not save the instructions: ${e instanceof Error ? e.message : "error"}`);
            }}
          />
        </Show>
      </div>
    </section>
  );
}

const AddMemberPicker = lazyPanel(() => import("./properties/MemberPicker").then((m) => m.BoardMemberPicker), "the member picker");

function Members(props: {
  ctx: SettingsCtx;
  rpc: ApiClient["rpc"];
  list: MembersList;
  tick: () => void;
  presence: PresenceUi | null;
  self: string | null;
  /** The daemon offers `add_member` and `remove_member` (manifest feature `board.members_admin`), and their picker's agents. */
  admin: { agents: () => Promise<Agent[]>; isMember: (agent: string) => Promise<boolean> } | null;
}): JSX.Element {
  const [busy, setBusy] = createSignal<string | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const [adding, setAdding] = createSignal("");
  const [addRole, setAddRole] = createSignal<"member" | "admin">("member");
  const [removing, setRemoving] = createSignal<Member | null>(null);
  /** The viewer's own demotion, waiting for its confirmation (M3), with the picker to put back on Cancel. */
  const [demoting, setDemoting] = createSignal<{ member: Member; select: HTMLSelectElement } | null>(null);
  const removal = busyState();
  onReadOnly(props.ctx, () => {
    setRemoving(null);
    setDemoting(null);
  });
  // The picker's agents: read once, when an admin opens the section.
  const [agents] = createResource(() => (props.admin !== null && props.ctx.editable() ? props.admin : false), (admin) => admin.agents().catch(() => []));
  /** Active agents that are not members (as loaded). */
  const candidates = createMemo(() => {
    props.tick();
    const members = new Set(props.list.rows.map((row) => row.agent.id));
    return (agents() ?? []).filter((agent) => agent.state === "active" && !members.has(agent.id));
  });
  const chosen = createMemo(() => candidates().find((agent) => agent.id === adding()));
  const label = createMemo(() => {
    const agent = chosen();
    return agent && agentLabel(agent);
  });
  createEffect(() => { if (adding() && !chosen()) setAdding(""); });
  const add = async (): Promise<void> => {
    const agent = chosen()?.id;
    const role = addRole();
    const admin = props.admin;
    if (agent === undefined || busy() !== null || admin === null) return;
    setBusy(agent);
    setError(null);
    try {
      // Never an add_member for a member (one beyond the loaded page included):
      // at another role it would change theirs.
      if (props.list.rows.some((row) => row.agent.id === agent) || (await admin.isMember(agent))) {
        const name = agents()?.find((a) => a.id === agent)?.name;
        setError(redactText(`${name ? `@${name}` : "That agent"} is already a member: change their role in the list.`));
        return;
      }
      // A member is added without a role: the daemon's default never demotes.
      const result = await props.ctx.write(`add:${agent}`, "add_member", { board: props.ctx.board(), agent, ...(role === "admin" ? { role } : {}) }, setError);
      if (result === undefined) return;
      if (props.ctx.accept(result)) props.list.applyMember(result.member, result.cursor);
      // Only the choice that was sent is cleared.
      if (adding() === agent) setAdding("");
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "error");
    } finally {
      setBusy(null);
    }
  };
  const remove = (): void => {
    const member = removing();
    if (member === null) return;
    const id = member.agent.id;
    void removal.run(async () => {
      const result = await props.ctx.write(`remove:${id}`, "remove_member", { board: props.ctx.board(), agent: id }, removal.setError);
      if (result === undefined) return;
      if (props.ctx.accept(result)) {
        props.list.applyLeft(id, result.cursor);
        if (id === props.self) props.ctx.store.applyMembership(false, cursorSeq(result.cursor));
      }
      if (id === props.self) reloadOnAccessEnd(props.rpc);
      if (removing()?.agent.id === id) setRemoving(null);
    });
  };
  const rows = (): Member[] => {
    props.tick();
    return presenceOrder(props.list, props.presence);
  };
  const state = (): { loading: boolean; error: boolean; more: boolean } => {
    props.tick();
    return { loading: props.list.loading, error: props.list.error, more: props.list.more };
  };
  const setRole = (member: Member, role: Exclude<BoardRole, "unknown">, select: HTMLSelectElement): void => {
    setBusy(member.agent.id);
    setError(null);
    void props.ctx.write(`role:${member.agent.id}`, "set_member_role", { board: props.ctx.board(), agent: member.agent.id, role }, setError).then((result) => {
      setBusy(null);
      if (result !== undefined && props.ctx.accept(result)) {
        props.list.applyRole(result.member.agent.id, result.member.role ?? "member", result.cursor);
        // The viewer's own role: the page turns read-only after a self-demotion.
        if (result.member.agent.id === props.self) props.ctx.store.applyMembership(true, cursorSeq(result.cursor), result.member.role ?? "member");
      }
      // A refusal (the last admin) leaves the role as it was.
      select.value = props.list.rows.find((row) => row.agent.id === member.agent.id)?.role ?? "member";
    });
  };
  return (
    <section class="settings-section" data-testid="settings-members" aria-labelledby="members-settings-title">
      <h3 id="members-settings-title">Members</h3>
      <p class="muted">Admins change settings and instructions and can move any card. {props.ctx.selfJoinAllowed
        ? "Agents join a board themselves, or when they are assigned, subscribed or mentioned."
        : "Agents cannot join this board themselves. Board administrators can grant access."}</p>
      <div class="settings-group">
        <ol class="members" data-testid="settings-member-list">
          <For each={rows()}>
            {(member) => (
              <li class="member-row" data-testid="settings-member" data-agent={member.agent.id} data-name={redactText(member.agent.name)} data-role={member.role ?? "member"}>
                <div class="settings-member-identity">
                  <PresenceDot ui={props.presence} agent={member.agent} />
                  <span class="member-name">{redactText(`@${member.agent.name}`)}</span>
                  <span class="member-status">{memberStatus(member, props.presence)}</span>
                </div>
                <span class="spacer" />
                {/* The push-reach mark in the row's free space, before the role control: the name, the status and the role control never move. */}
                <DeliveryMark delivery={member.delivery} />
                <Show
                  when={props.ctx.editable()}
                  fallback={
                    <span class="role-chip" data-testid="member-role" data-role={member.role ?? "member"}>
                      {member.role === "admin" ? "admin" : "member"}
                    </span>
                  }
                >
                  <select
                    class="settings-role"
                    data-testid="member-role-select"
                    aria-label={redactText(`Role of @${member.agent.name}`)}
                    disabled={busy() !== null}
                    value={member.role === "admin" ? "admin" : "member"}
                    onChange={(e) => {
                      const role = e.currentTarget.value === "admin" ? "admin" : "member";
                      // Demoting yourself ends your own editing: asked first.
                      if (member.agent.id === props.self && member.role === "admin" && role === "member") setDemoting({ member, select: e.currentTarget });
                      else setRole(member, role, e.currentTarget);
                    }}
                  >
                    <option value="member">member</option>
                    <option value="admin">admin</option>
                  </select>
                  <Show when={props.admin}>
                    <button
                      type="button"
                      class="tool"
                      data-testid="member-remove"
                      aria-label={redactText(`Remove @${member.agent.name}`)}
                      onClick={() => {
                        removal.setError(null);
                        setRemoving(member);
                      }}
                    >
                      Remove
                    </button>
                  </Show>
                </Show>
              </li>
            )}
          </For>
        </ol>
        <Show when={state().loading && rows().length === 0}>
          <p class="settings-form muted">Loading…</p>
        </Show>
        <Show when={props.admin && props.ctx.editable()}>
          <form
            class="settings-form settings-member-add"
            data-testid="member-add-form"
            aria-label="Add a member"
            onSubmit={(e) => {
              e.preventDefault();
              void add();
            }}
          >
            <div class="settings-add-agent">
              <SelectTrigger label="Agent to add" hideLabel testid="member-add-agent"
                value={label()} placeholder={agents.loading ? "Loading agents…" : "Choose an agent"}
                menu={(state) => {
                  createEffect(() => {
                    if (!state.open) return;
                    // Until the menu loads, focus is still on the trigger.
                    const anchor = state.returnFocus?.();
                    const escape = (event: KeyboardEvent): void => {
                      if (event.key !== "Escape" || event.defaultPrevented || isComposing(event)) return;
                      event.preventDefault();
                      state.onOpenChange(false);
                    };
                    anchor?.addEventListener("keydown", escape);
                    onCleanup(() => anchor?.removeEventListener("keydown", escape));
                  });
                  return <Show when={state.open}>
                    <AddMemberPicker {...state} agents={candidates()} ready={agents() !== undefined} self={null}
                      emptyText={agents.loading ? "Loading agents…" : undefined}
                      presence={props.presence} selected={adding() ? [adding()] : []} optionTestid="member-add-option"
                      onPick={(id) => { if (id !== null) setAdding(id); }} />
                  </Show>;
                }} />
            </div>
            <select class="settings-role" data-testid="member-add-role" aria-label="Role" value={addRole()} onChange={(e) => setAddRole(e.currentTarget.value === "admin" ? "admin" : "member")}>
              <option value="member">member</option>
              <option value="admin">admin</option>
            </select>
            <Button variant="primary" size="sm" type="submit" testid="member-add" disabled={!chosen() || busy() !== null}>
              Add member
            </Button>
          </form>
        </Show>
      </div>
      <Show when={removing()}>
        {(member) => (
          <Show
            when={member().agent.id === props.self}
            fallback={
              <Confirm title={redactText(`Remove @${member().agent.name} from the board?`)} ok="Remove member" busy={removal.busy()} error={removal.error()} confirm={remove} cancel={() => setRemoving(null)}>
                <p>Their claims, owned items and item subscriptions stay until handed off, and they stop getting the board's notifications. The board's last admin cannot be removed.</p>
              </Confirm>
            }
          >
            <Confirm title="Leave this board?" ok="Leave board" busy={removal.busy()} error={removal.error()} confirm={remove} cancel={() => setRemoving(null)}>
              <p data-testid="confirm-leave">
                You stop being a member: you lose admin rights and the board's notifications, and only another admin or the local administrator can add you back as an admin. Your claims,
                owned items and item subscriptions stay until handed off. The board's last admin cannot leave.
              </p>
            </Confirm>
          </Show>
        )}
      </Show>
      <Show when={demoting()}>
        {(pending) => (
          <Confirm
            title="Make yourself a member?"
            ok="Give up admin"
            busy={busy() !== null}
            error={null}
            cancel={() => {
              pending().select.value = "admin";
              setDemoting(null);
            }}
            confirm={() => {
              const { member, select } = pending();
              setDemoting(null);
              setRole(member, "member", select);
            }}
          >
            <p data-testid="confirm-demote-self">
              You will lose admin rights on this board: its settings turn read-only for you at once, and only another admin or the local administrator can make you an admin again.
              The board's last admin cannot step down.
            </p>
          </Confirm>
        )}
      </Show>
      <Show when={error()}>
        <p class="notice error" role="alert" data-testid="settings-members-error">
          {redactText(error() ?? "")}
        </p>
      </Show>
      <Show when={state().error}>
        <p class="notice error" role="alert">
          Could not load the members.{" "}
          <Button variant="secondary" size="sm" disabled={state().loading} onClick={() => void props.list.retry()}>
            Retry
          </Button>
        </p>
      </Show>
      <Show when={state().more && !state().error}>
        <Button variant="secondary" size="sm" class="more" disabled={state().loading} onClick={() => void props.list.loadMore()}>
          More
        </Button>
      </Show>
    </section>
  );
}

function Danger(props: { ctx: SettingsCtx; board: Accessor<Board> }): JSX.Element {
  const [confirming, setConfirming] = createSignal(false);
  const { busy, error, setError, run } = busyState();
  onReadOnly(props.ctx, () => setConfirming(false));
  const remove = (): void => {
    // The board the delete is for, as the address names it (it follows renames).
    const slug = props.board().slug;
    void run(async () => {
      if ((await props.ctx.write("delete-board", "delete_board", { board: props.ctx.board() }, setError)) === undefined) return;
      // The board is gone: back to the board picker, unless the viewer moved
      // to another board (or the picker) while the delete was in flight.
      if (parseRoute(location.hash)?.slug === slug) navigateAnyway("#/");
    });
  };
  return (
    <section class="settings-section danger-zone" data-testid="settings-danger" aria-labelledby="danger-title">
      <h3 id="danger-title">Danger zone</h3>
      <div class="settings-group">
        <div class="settings-form editor-actions">
          <span class="muted">Delete the board with every task, project, comment, status and label on it. This cannot be undone.</span>
          <span class="spacer" />
          <Show when={props.ctx.editable()}>
            <Button variant="destructive" size="sm" testid="board-delete" onClick={() => {
                setError(null);
                setConfirming(true);
              }}>
              Delete board…
            </Button>
          </Show>
        </div>
      </div>
      <Show when={confirming()}>
        <Confirm title={redactText(`Delete the board “${props.board().name}”?`)} ok="Delete board" typed={props.board().slug} busy={busy()} error={error()} confirm={remove} cancel={() => setConfirming(false)}>
          <p>Every item, comment, status and label on it is deleted for good, and its agents lose it.</p>
        </Confirm>
      </Show>
    </section>
  );
}

/**
 * The board's former slugs (manifest `board.alias_release`):
 * old links and references keep working through them. Admins release one
 * behind the page's confirmation (links using it stop working and any board
 * can take the slug); anyone else sees the list read-only. The list follows
 * `get_board` and the board stream (`AliasList`), so a release by anyone
 * shows at once; a refusal shows inline under the list.
 */
function FormerSlugs(props: { ctx: SettingsCtx; list: AliasList; tick: () => void; changed: () => void; reread: () => void; failed: Accessor<boolean> }): JSX.Element {
  const ctx = props.ctx;
  const [releasing, setReleasing] = createSignal<string | null>(null);
  const { busy, error, setError, run } = busyState();
  onReadOnly(ctx, () => setReleasing(null));
  const aliases = (): readonly string[] | null => {
    props.tick();
    return props.list.aliases;
  };
  const release = (slug: string): void => {
    void run(async () => {
      const result = await ctx.write(`release-alias ${slug}`, "release_board_alias", { board: ctx.board(), alias: slug }, setError);
      setReleasing(null);
      if (result === undefined) {
        // Refused: the list may be out of date (released by someone else meanwhile), so read it again.
        props.reread();
        return;
      }
      if (ctx.accept(result)) {
        props.list.applyReleased(slug, cursorSeq(result.cursor));
        props.changed();
      }
    });
  };
  /** The list as read; empty while the first read is pending or failed. */
  const list = (): readonly string[] => aliases() ?? [];
  return (
    // Shown once read, and also when the board's read failed (else General would hide it with no word).
    <Show when={aliases() !== null || props.failed()}>
        <section class="settings-section" data-testid="settings-former-slugs" aria-labelledby="former-slugs-title">
          <h3 id="former-slugs-title">Former slugs</h3>
          <p class="muted">Old links and references that use these slugs still reach this board, and no other board can take them while they're kept.</p>
          {/* The page's load-error notice (as Statuses'): Retry reads the board again. */}
          <Show when={props.failed()}>
            <p class="notice error" role="alert" data-testid="former-slugs-load-error">
              Could not load the former slugs.{" "}
              <button type="button" class="tool" onClick={() => props.reread()}>
                Retry
              </button>
            </p>
          </Show>
          <Show
            when={list().length > 0}
            fallback={
              <Show when={aliases() !== null}>
                  <p class="settings-group settings-form muted" data-testid="former-slugs-empty">None: this board has kept its first slug.</p>
              </Show>
            }
          >
            <ul class="settings-group settings-list" data-testid="former-slug-list">
              <For each={list()}>
                {(slug) => (
                  <li class="settings-row" data-testid="former-slug" data-slug={slug}>
                    <code class="status-name">{slug}</code>
                    <span class="spacer" />
                    <Show when={ctx.editable()}>
                      <Button variant="ghost-destructive" size="sm" testid="former-slug-release" disabled={busy()} onClick={() => {
                          setError(null);
                          setReleasing(slug);
                        }}>
                        Release…
                      </Button>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
          {/* The page's inline refusal (as General's): the kit's Notice would add a shared chunk the first load names. */}
          <Show when={error()}>
            {(text) => (
              <p class="notice error" role="alert" data-testid="former-slugs-error">
                {text()}
              </p>
            )}
          </Show>
          {/* The page's own confirmation (as the rename and delete): the kit's ConfirmDialog would make
              this lazy page load another stylesheet, which the first load would have to name. */}
          <Show when={releasing()}>
            {(slug) => (
              <Confirm title={`Release ${slug()}?`} ok="Release" busy={busy()} error={null} confirm={() => release(slug())} cancel={() => setReleasing(null)}>
                <p data-testid="former-slug-release-text">Links using it stop working, and any board can take the slug.</p>
              </Confirm>
            )}
          </Show>
        </section>
    </Show>
  );
}

type Section = "general" | "instructions" | "members" | "statuses" | "labels";
const SECTIONS: readonly (readonly [Section, string])[] = [
  ["general", "General"],
  ["instructions", "Instructions"],
  ["members", "Members"],
  ["statuses", "Statuses"],
  ["labels", "Labels"],
];

/** Whether `agent` is a member of `board`, read over every `list_members` page (at most 1,000 members). */
async function isMember(rpc: ApiClient["rpc"], board: string, agent: string): Promise<boolean> {
  let after: string | undefined;
  for (let page = 0; page < 4; page += 1) {
    const result = await rpc("list_members", { board, limit: 500, ...(after ? { after } : {}) });
    if (result.items.some((member) => member.agent.id === agent)) return true;
    if (result.next === undefined) return false;
    after = result.next;
  }
  return false;
}

export function settingsSnapshot(current: Board | null, held: Board | null): Board | null {
  return current ?? held;
}

/** Wait for any in-flight entity table before an editor projects its text. */
export default async function loadBoardSettings(): Promise<typeof BoardSettings> {
  await tokenTableSettled();
  return BoardSettings;
}

function BoardSettings(props: BoardSettingsProps): JSX.Element {
  const controller = props.controller;
  const store = controller.store;
  const board = createMemo<Board | null>((held) => {
    props.view.board();
    return settingsSnapshot(store.board(), held);
  }, null);
  const id = (): string => controller.boardRef;
  const statuses = new StatusSets();
  const members = new MembersList(props.client.rpc, id());
  /** The board's former slugs (manifest `board.alias_release`), from `get_board` and the stream. */
  const formerSlugs = props.client.manifest?.features.includes(ALIAS_RELEASE_FEATURE) ? new AliasList() : null;
  const [aliasTick, setAliasTick] = createSignal(0, { equals: false });
  const [tick, setTick] = createSignal(0, { equals: false });
  const [setsFailed, setSetsFailed] = createSignal(false);
  const offSets = statuses.subscribe(() => setTick(0));
  const offMembers = members.subscribe(() => setTick(0));
  const unauthorized = (error: unknown): void => {
    if (errorCode(error) === "unauthorized") props.onUnauthorized();
  };
  /** Both kinds' statuses, read again on every board reload (events in the gap were missed). */
  const readSets = (): void => {
    setSetsFailed(false);
    const timeline = store.timeline;
    props.client.rpc("get_board", { board: id() }).then(
      (info) => {
        // A read sent before a timeline reset is not applied: the reset's own read decides.
        if (store.boardUnavailable || timeline !== store.timeline || cursorStoreId(info.cursor) !== store.storeId) return;
        statuses.applySet("task", info.task_statuses, info.cursor);
        statuses.applySet("project", info.project_statuses, info.cursor);
        if (formerSlugs !== null) {
          formerSlugs.applyRead(info.aliases, info.cursor);
          setAliasTick(0);
        }
      },
      (error: unknown) => {
        setSetsFailed(true);
        unauthorized(error);
      },
    );
  };
  const offTap = props.tap((event) => {
    statuses.applyEvent(event);
    members.applyEvent(event);
    // A release drops a former slug at once; a rename adds one, which the board's read brings.
    const aliasChange = formerSlugs?.applyEvent(event) ?? "none";
    if (aliasChange === "released") setAliasTick(0);
    else if (aliasChange === "reread") readSets();
  });
  // A reload within one timeline re-reads (events in the gap were missed); one
  // after a reset or from another store (a restore can rewind seqs in the same
  // store) first forgets every seq the status sets and the member roles hold.
  let timeline = store.timeline;
  const offReload = props.onReload(() => {
    if (store.timeline !== timeline) {
      timeline = store.timeline;
      statuses.reset();
      // The former slugs too: the restore's read is taken whatever its seq.
      formerSlugs?.reset();
    }
    readSets();
    // The members list makes the same choice: it forgets its seqs only in a new timeline.
    void members.refresh(store.timeline).catch(unauthorized);
  });
  if (!props.hidden) {
    readSets();
    void members.refresh(store.timeline).catch(unauthorized);
  }
  onCleanup(() => {
    offSets();
    offMembers();
    offTap();
    offReload();
  });

  /**
   * What the viewer may do here. Only a known admin edits (a known member
   * where the daemon has no `board.roles`); an unknown role is read-only
   * until it is known ("checking"), or until a retried read says it
   * ("failed": the membership read failed).
   */
  const access = createMemo((): "edit" | "read-only" | "checking" | "failed" => {
    props.view.board();
    if (props.hidden || store.boardUnavailable) return "checking";
    const { member, admin } = store;
    if (member === false || admin === false || store.self === null) return "read-only";
    // A failed read wins over a role it could not confirm (one carried over a
    // stream reset), so the page goes read-only with Retry.
    if (store.membershipFailed) return "failed";
    if (store.roles ? admin === true : member === true) return "edit";
    return "checking";
  });
  const editable = createMemo(() => access() === "edit");
  /** Access confirmed lost: open editors close and drafts are dropped. An unknown role is not this. */
  const lost = createMemo(() => access() === "read-only");
  const features = props.client.manifest?.features ?? [];
  const selfJoinAllowed = allowsBoardSelfJoin(features);

  // Unsaved changes (M2): each section registers what it holds unsaved, with
  // the tab's draft registry (`navGuard.ts`) under the section's name. While
  // any is dirty, leaving the section or the page asks first (App's
  // question, for in-app links and every other hash change), and closing the
  // tab warns (App's too). Drafts keep counting while the role is only
  // unknown (being read again, a failed read): they wait for Retry. Once
  // access is lost they are dropped by design, so nothing counts.
  const trackDirty = (section: string, source: Accessor<boolean>, onDiscard?: () => void): void => {
    onCleanup(registerDraft(section, () => !lost() && source(), "leave", onDiscard));
  };
  const keys = new Map<string, { fingerprint: string; key: string }>();
  /** Each write's answer, with the timeline its request was sent in (`accept`). */
  const issued = new WeakMap<object, number>();
  const ctx: SettingsCtx = {
    store,
    selfJoinAllowed,
    view: props.view,
    statuses,
    board: id,
    editable,
    lost,
    notify: props.notify,
    aliases: features.includes("board.slug_aliases"),
    trackDirty,
    accept: (answer) => {
      // An answer to a request sent before a timeline reset is not applied (the reset's reads decide).
      if (store.boardUnavailable || issued.get(answer) !== store.timeline) return false;
      if (cursorStoreId(answer.cursor) === store.storeId) return true;
      void controller.reset().catch(() => undefined);
      return false;
    },
    async write(action, method, params, fail, canSend) {
      // Only a known admin sends (the daemon lets members change labels, for one).
      if (!editable()) {
        fail(lost() ? READ_ONLY : ROLE_UNKNOWN);
        return undefined;
      }
      const fingerprint = `${method} ${JSON.stringify(params)}`;
      let entry = keys.get(action);
      if (entry?.fingerprint !== fingerprint) {
        entry = { fingerprint, key: newIdempotencyKey() };
        keys.set(action, entry);
      }
      const mark = store.membershipMark;
      try {
        const sent = store.timeline;
        if (canSend) {
          const welcome = await props.client.hello();
          if (!canSend()) return undefined;
          if (!canSetAppearance(welcome.manifest?.features)) throw new Error("Board appearance editing is unavailable.");
        }
        const result = await props.client.rpc(method, params, undefined, { idempotency_key: entry.key });
        issued.set(result, sent);
        // Done: the next change under this action is a new request.
        if (keys.get(action) === entry) keys.delete(action);
        return result;
      } catch (error) {
        if (errorCode(error) === "unauthorized") props.onUnauthorized();
        else if (errorCode(error) === "forbidden" && errorReason(error) === ADMIN_REQUIRED) {
          controller.refusedNotAdmin(mark);
          fail(READ_ONLY);
        } else if (errorCode(error) === "conflict" && errorReason(error) === "not_a_member") {
          controller.refusedNotMember(mark);
          fail(boardMembershipGuidance("Join this board to change its settings.", selfJoinAllowed, error));
        } else {
          // The rename cap and a former slug gone meanwhile, in words.
          const worded = errorReason(error) === "too_many_aliases" || (method === "release_board_alias" && errorCode(error) === "not_found") ? aliasError(error) : undefined;
          fail(worded ?? (error instanceof Error ? error.message : "error"), error);
        }
        return undefined;
      }
    },
  };

  const section = createMemo((): Section => SECTIONS.find(([key]) => key === props.section())?.[0] ?? "general");
  const smallScreen = matchMedia("(width < 600px)");
  const [mobile, setMobile] = createSignal(smallScreen.matches);
  const resize = (): void => { setMobile(smallScreen.matches); };
  smallScreen.addEventListener("change", resize);
  onCleanup(() => smallScreen.removeEventListener("change", resize));

  const [tabStrip, setTabStrip] = createSignal<HTMLDivElement>();
  const [panel, setPanel] = createSignal<HTMLDivElement>();
  const [panelTabStop, setPanelTabStop] = createSignal(false);
  createEffect(() => {
    const content = panel();
    if (!mobile() || !content) return;
    const updateTabStop = (): void => {
      const controls = [...content.querySelectorAll<HTMLElement>(FOCUSABLE)];
      setPanelTabStop(!controls.some((el) => el.tabIndex >= 0 && el.getClientRects().length > 0 && !el.closest("[inert]")));
    };
    updateTabStop();
    const observer = new MutationObserver(updateTabStop);
    observer.observe(content, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["disabled", "hidden", "href", "inert", "tabindex"],
    });
    onCleanup(() => observer.disconnect());
  });
  const revealTab = (tab: HTMLAnchorElement, focus: boolean): void => {
    const strip = tab.parentElement;
    if (!strip) return;
    const { left, right } = tab.getBoundingClientRect();
    const start = strip.getBoundingClientRect().left + strip.clientLeft;
    const end = start + strip.clientWidth;
    if (left < start) strip.scrollLeft += left - start;
    else if (right > end) strip.scrollLeft += right - end;
    if (focus) tab.focus({ preventScroll: true });
  };

  let tabMove: { from: Element | null; to: HTMLAnchorElement } | undefined;
  createEffect(() => {
    const active = section();
    const strip = tabStrip();
    const move = tabMove;
    tabMove = undefined;
    if (!mobile() || !strip || props.hidden) return;
    const tab = strip.querySelector<HTMLAnchorElement>(`[data-section="${active}"]`);
    if (!tab) return;

    const focused = document.activeElement;
    revealTab(tab, strip.contains(focused) || (move?.to === tab && (focused === move.from || focused === document.body)));
  });

  const activateTab = (tab: HTMLAnchorElement): void => {
    const current = tabStrip()?.querySelector<HTMLAnchorElement>('[aria-selected="true"]');
    if (!current || current === tab) return;
    const from = document.activeElement;
    const go = (): void => {
      if (!tab.isConnected) return;
      tabMove = { from, to: tab };
      navigateAnyway(tab.hash);
    };
    const focusOnCancel = (): void => {
      const selected = tabStrip()?.querySelector<HTMLAnchorElement>('[aria-selected="true"]');
      if (selected) revealTab(selected, true);
    };
    if (!navigationBlocked(tab.hash, go, focusOnCancel)) go();
  };

  const onSectionKey = (e: KeyboardEvent & { currentTarget: HTMLDivElement }): void => {
    if (!mobile() || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
    const tabs = [...e.currentTarget.querySelectorAll<HTMLAnchorElement>("[role=tab]")];
    const at = tabs.findIndex((tab) => tab === e.target);
    if (at < 0) return;
    const next = e.key === "ArrowRight" ? (at + 1) % tabs.length
      : e.key === "ArrowLeft" ? (at + tabs.length - 1) % tabs.length
      : e.key === "Home" ? 0 : e.key === "End" ? tabs.length - 1 : e.key === " " ? at : -1;
    if (next < 0) return;
    e.preventDefault();
    const tab = tabs[next];
    if (tab?.getAttribute("aria-selected") === "true") revealTab(tab, true);
    else if (tab) activateTab(tab);
  };

  const clickedTab = (e: MouseEvent): HTMLAnchorElement | null => {
    if (!mobile() || e.defaultPrevented || e.button !== 0 || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return null;
    const tab = e.target instanceof Element ? e.target.closest<HTMLAnchorElement>("a[role=tab]") : null;
    return tab && tabStrip()?.contains(tab) ? tab : null;
  };
  // Set the prompt's focus return target before App handles link clicks.
  const onSectionClick = (e: MouseEvent): void => {
    const tab = clickedTab(e);
    if (!tab) return;
    e.preventDefault();
    activateTab(tab);
  };
  window.addEventListener("click", onSectionClick, true);
  onCleanup(() => window.removeEventListener("click", onSectionClick, true));

  return (
    <Show when={board()}>
      {(b) => (
        <section ref={countEdits} class="board-settings" hidden={props.hidden} data-testid="board-settings" data-editable={editable() ? "true" : "false"} data-access={access()} data-section={section()} aria-labelledby="settings-title">
          <nav class="settings-nav" aria-label="Settings sections">
            <a class="settings-back" href={boardHash(b().slug, "task")} data-testid="settings-back">
              ‹ Back to the board
            </a>
            <h2 id="settings-title">Settings</h2>
            <div
              ref={setTabStrip}
              class="settings-nav-links"
              role={mobile() ? "tablist" : undefined}
              aria-labelledby={mobile() ? "settings-title" : undefined}
              onKeyDown={onSectionKey}
              onMouseDown={(e) => { if (clickedTab(e)) e.preventDefault(); }}
            >
              <For each={SECTIONS}>
                {([key, label]) => (
                  <a
                    id={`settings-tab-${key}`}
                    class="settings-nav-item"
                    href={settingsHash(b().slug, mobile() && key === "general" && !props.section() ? undefined : key)}
                    data-testid="settings-nav"
                    data-section={key}
                    role={mobile() ? "tab" : undefined}
                    aria-current={!mobile() && section() === key ? "page" : undefined}
                    aria-selected={mobile() ? section() === key : undefined}
                    aria-controls={mobile() ? "settings-panel" : undefined}
                    tabindex={mobile() ? (section() === key ? 0 : -1) : undefined}
                  >
                    {label}
                  </a>
                )}
              </For>
            </div>
          </nav>
          <div class="settings-content">
            <Switch>
              <Match when={access() === "read-only"}>
                <p class="notice" role="status" data-testid="settings-readonly">
                  {READ_ONLY}
                </p>
              </Match>
              <Match when={access() === "checking"}>
                <p class="notice" role="status" data-testid="settings-role-checking">
                  Checking your role… Settings are read-only until it is known.
                </p>
              </Match>
              <Match when={access() === "failed"}>
                <p class="notice error" role="alert" data-testid="settings-role-error">
                  Couldn't check your role on this board, so settings are read-only.{" "}
                  <button type="button" class="tool" data-testid="settings-role-retry" onClick={() => controller.retryMembership()}>
                    Retry
                  </button>
                </p>
              </Match>
            </Switch>
            <div
              ref={setPanel}
              id="settings-panel"
              role={mobile() ? "tabpanel" : undefined}
              aria-labelledby={mobile() ? `settings-tab-${section()}` : undefined}
              tabindex={mobile() && panelTabStop() ? 0 : undefined}
              hidden={!selfJoinAllowed && (access() === "checking" || access() === "failed")}
            >
              <Switch>
                <Match when={section() === "general"}>
                  <General ctx={ctx} board={b} client={props.client} estimates={features.includes(ITEM_ESTIMATE_FEATURE)}
                    openAppearance={props.section() === "appearance"} setOpenAppearance={props.setOpenAppearance} />
                  <Show when={formerSlugs}>
                    {(list) => <FormerSlugs ctx={ctx} list={list()} tick={aliasTick} changed={() => setAliasTick(0)} reread={readSets} failed={setsFailed} />}
                  </Show>
                  <Show when={hasDeleteBoard(props.client.manifest)}>
                    <Danger ctx={ctx} board={b} />
                  </Show>
                </Match>
                <Match when={section() === "instructions"}>
                  <Instructions ctx={ctx} board={b} controller={controller} guarded={features.includes("board.instructions_edit")} onUnauthorized={props.onUnauthorized} refs={props.refs} />
                </Match>
                <Match when={section() === "members"}>
                  <Members
                    ctx={ctx}
                    rpc={props.client.rpc}
                    list={members}
                    tick={tick}
                    presence={props.presence}
                    self={props.client.agent?.id ?? null}
                    admin={
                      props.client.manifest?.features.includes("board.members_admin")
                        ? { agents: () => listAgents(props.client.rpc), isMember: (agent) => isMember(props.client.rpc, id(), agent) }
                        : null
                    }
                  />
                </Match>
                <Match when={section() === "statuses"}>
                  <StatusesSection ctx={ctx} tick={tick} loadError={setsFailed()} retry={readSets} />
                </Match>
                <Match when={section() === "labels"}>
                  <LabelsSection ctx={ctx} />
                </Match>
              </Switch>
            </div>
          </div>
        </section>
      )}
    </Show>
  );
}
