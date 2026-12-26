// The item panel's Related and duplicate sections (tasks only; manifest feature
// `item.relations`), its own lazy chunk: "Duplicates #7 Title", "Is
// duplicated by …" and "Is related to …" (each a link to that task's panel,
// on its own board when it is elsewhere), add and remove for related tasks,
// and "Mark as duplicate of…": a picker taking `#12` or `board#12`, an
// optional "Move dependents to the canonical task" (`repoint_deps`), and the
// refusals explained inline (a chain names the right canonical, the move
// policy, the limits, a cross-board repoint without
// `task.cross_board_dependencies`). The lists come from the item
// store, reconciled by seq (`store/item.ts`); writes follow the panel's rules
// (`write`: disabled while a reload is pending, failures as its notice).
import { createEffect, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import type { ItemCard, RelatedItem, Rpc } from "../api/types";
import { MAX_RELATIONS } from "../api/types";
import { itemHash } from "../route";
import { parseTask, pickedTaskRef, relatedRef, relationMembershipRefusal, type TypedTask } from "../relations";
import { errorCode, errorReason, isNotMember, type ItemController } from "../store/itemController";
import type { ItemPickerProps } from "./ItemPicker";
import { redactText } from "../safeLinks";
import "./panelStyles";
import { capped } from "./capped";
import { addForm, ColumnRow, SectionAdd, SectionHeading } from "./addForm";
import { dismissPending, onItemAction, restoreItemFocus, type ItemActionRequest } from "./itemActions";
import { TaskReference } from "./TaskReference";
import { knownBoardName } from "./BoardPicker";
import { useBoardLabel } from "./Activity";

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

export interface RelationsProps {
  controller: ItemController;
  track: () => void;
  write: Write;
  frozen: () => boolean;
  action: ItemActionRequest;
  /** This board's slug and id. */
  slug: () => string;
  addressBoard?: string;
  boardId: string;
  /** Another board's slug, when known. */
  boardSlug: (board: string, field?: "slug" | "name") => string | undefined;
  /** This task's number. */
  number: number;
  /** The daemon has `task.cross_board_dependencies`: dependents may move to another board's canonical. */
  crossBoard?: boolean;
  /** The daemon has `item.title_search`: without it the pickers take typed references only. */
  titleSearch?: boolean;
  /** For the pickers' title search. */
  rpc: Rpc;
  readOnly: () => boolean;
}

function details(error: unknown): Record<string, unknown> {
  const value = typeof error === "object" && error !== null ? (error as { details?: unknown }).details : undefined;
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
}

/**
 * The task picker (`ItemPicker`, with the combobox and the title search) is
 * loaded on demand: a typical task open shows the relations
 * but adds none. Pointing at or focusing "Relate…" or "Mark as duplicate of…"
 * starts the load, and a form opens once the picker is there. One load serves
 * every panel; a failed load is forgotten, so the next try imports again.
 */
type PickerModule = typeof import("./relationPicker");
type DuplicateModule = typeof import("./DuplicateEditor");
let pickerModule: PickerModule | undefined;
let pickerPending: Promise<PickerModule> | undefined;
let duplicatePending: Promise<DuplicateModule> | undefined;

function loadPicker(): Promise<PickerModule> {
  pickerPending ??= import("./relationPicker").then(
    (module) => (pickerModule = module),
    (error: unknown) => {
      pickerPending = undefined;
      throw error;
    },
  );
  return pickerPending;
}

function loadDuplicate(): Promise<DuplicateModule> {
  duplicatePending ??= import("./DuplicateEditor").catch((error: unknown) => {
    duplicatePending = undefined;
    throw error;
  });
  return duplicatePending;
}

export default function RelationsSection(p: RelationsProps): JSX.Element {
  const [busy, setBusy] = createSignal(false);
  const [relateInput, setRelateInput] = createSignal("");
  const adder = addForm();
  const [relateError, setRelateError] = createSignal<string | null>(null);
  const duplicate = addForm();
  /** The picker's module once loaded; a form shows only with it. */
  const [picker, setPicker] = createSignal<PickerModule | undefined>(pickerModule);
  const [editor, setEditor] = createSignal<DuplicateModule["DuplicateEditor"]>();
  const [pickerFailed, setPickerFailed] = createSignal(false);
  let alive = true;
  /** The section, for the outside press and the focus that leaves it while an open waits for the picker. */
  let section: HTMLElement | undefined;
  /** The two buttons that open a form, to give the focus back to one when its open is cancelled. */
  let relateButton: HTMLElement | undefined;
  /** Ends the open that waits for the picker, if one does. */
  let stopWaiting: (() => void) | undefined;
  createEffect(() => { if (p.frozen()) stopWaiting?.(); });
  onCleanup(() => {
    alive = false;
    stopWaiting?.();
  });
  const preload = (): void => {
    if (picker() === undefined) loadPicker().then((module) => alive && setPicker(() => module), () => undefined);
  };
  /**
   * Runs `open` once the picker is loaded: at once when it is, else after the
   * load. `focused` tells whether the focus is still where it was when the
   * viewer asked, so a form opened late does not take the focus from where the
   * viewer moved on to (as `addForm.openPolitely`).
   */
  const withPicker = (open: (focused: boolean) => void, opener: HTMLElement | undefined, marking = false): void => {
    setPickerFailed(false);
    stopWaiting?.();
    if (picker() && (!marking || editor())) return open(true);
    const asked = document.activeElement;
    // Until the picker is there, Escape, a press outside the section or focus leaving it cancels the open
    // (as the due date's does), and a cancelled open never shows its form when the picker arrives.
    let waiting = true;
    const stop = dismissPending(opener, () => { waiting = false; },
      (node) => section?.contains(node) === true || opener?.contains(node) === true);
    const done = (): void => {
      waiting = false;
      stop();
      if (stopWaiting === done) stopWaiting = undefined;
    };
    stopWaiting = done;
    Promise.all([loadPicker(), marking ? loadDuplicate() : undefined]).then(
      ([module, duplicateModule]) => {
        if (!alive) return;
        setPicker(() => module);
        if (duplicateModule) setEditor(() => duplicateModule.DuplicateEditor);
        if (waiting && !p.frozen()) open(document.activeElement === asked);
        done();
      },
      () => {
        // An open that was cancelled meanwhile shows no failure.
        const live = waiting;
        done();
        if (alive && live) setPickerFailed(true);
      },
    );
  };
  const toggleRelate = (): void => {
    withPicker((focused) => (focused ? adder.toggle() : adder.openPolitely()), relateButton);
  };
  onItemAction(p.action, "relate", p.frozen, (trigger) => {
    withPicker(() => adder.openPolitely(trigger), trigger);
  });
  onItemAction(p.action, "duplicate", p.frozen, (trigger) => {
    withPicker(() => duplicate.openPolitely(trigger), trigger, true);
  });
  const preloadOn = (el: HTMLElement): void => {
    el.addEventListener("pointerenter", preload);
    el.addEventListener("focus", preload);
  };
  /** The loaded picker; only rendered inside a form, which opens after the load. */
  const Picker = (props: Pick<ItemPickerProps, "label" | "exclude" | "value" | "onValue" | "onPick" | "invalid" | "testid">): JSX.Element => (
    <Show when={picker()}>
      {(module) => {
        const Loaded = module().ItemPicker;
        return <Loaded
          rpc={p.rpc}
          titleSearch={p.titleSearch === true}
          label={`${props.label}: ${p.titleSearch ? "search by title, or " : ""}#12 or board#12`}
          placeholder={`${p.titleSearch ? "Search by title, " : ""}#12 or board#12`}
          preferBoard={() => p.boardId}
          kind="task"
          exclude={props.exclude}
          slugOf={slugOf}
          statusName={statusName}
          value={props.value}
          onValue={props.onValue}
          onPick={props.onPick}
          invalid={props.invalid}
          disabled={frozen()}
          maxLength={160}
          testid={props.testid}
        />;
      }}
    </Show>
  );

  const frozen = p.frozen;
  const relations = () => {
    p.track();
    return p.controller.store.relations;
  };
  const duplicateRows = capped(() => relations().duplicates);
  const relatedRows = capped(() => relations().related);
  const card = (): ItemCard | null => {
    p.track();
    return p.controller.store.card;
  };
  /** The canonical: from the relation lists, else (no read with relations yet) the card's. */
  const duplicateOf = (): RelatedItem | { id: string; board_id: string; number: number; title?: string } | undefined => {
    const lists = relations();
    if (lists.known) return lists.duplicateOf;
    return card()?.duplicate_of;
  };
  const name = (item: { board_id: string; number: number }): string => relatedRef(item, p.boardId, p.boardSlug);
  // The pickers: a title search, this board's matches first; a pick is
  // named as typed would be (`#12` here, `board#12` elsewhere).
  const slugOf = (id: string): string | undefined => (id === p.boardId ? p.slug() : p.boardSlug(id));
  const statusName = (task: ItemCard): string | undefined => (task.board_id === p.boardId ? p.controller.status(task.status_id)?.name : undefined);
  const picked = (ref: string, task?: ItemCard): string => (task && task.board_id === p.boardId ? `#${task.number}` : ref);
  const notSelf = (task: ItemCard): boolean => task.board_id === p.boardId && task.number === p.number;
  const href = (item: { board_id: string; number: number }): string =>
    // Another board by its id, which survives a rename (the board view then
    // shows its current slug); the cached slug is only for the name.
    itemHash(item.board_id === p.boardId ? (p.addressBoard ?? p.slug()) : item.board_id, "task", item.number);
  const typedName = (typed: TypedTask): string => (typed.number === 0 ? "that task" : typed.board === null ? `#${typed.number}` : `${typed.board}#${typed.number}`);

  /** Relates the task in the field, or a picked one (`text`). */
  const relate = (e?: SubmitEvent, text?: string, displayed?: string): void => {
    e?.preventDefault();
    // What the field showed: cleared on success only if nothing was typed since (it stays editable).
    const shown = relateInput();
    const submitted = text ?? shown;
    if (busy() || frozen() || submitted.trim() === "") return;
    const typed = parseTask(submitted, p.slug(), p.addressBoard);
    if (typed === null) return void setRelateError("Enter a task, like #12 or board#12.");
    if (typed.board === null && typed.number === p.number) return void setRelateError("A task cannot be related to itself.");
    if (relations().related.length >= MAX_RELATIONS) return void setRelateError(`A task can have at most ${MAX_RELATIONS} related tasks.`);
    setRelateError(null);
    let refused: string | null = null;
    void p
      .write("relate the tasks", setBusy, async () => {
        try {
          await p.controller.relate(typed.ref);
        } catch (error) {
          refused = relateRefusal(error, displayed ?? typedName(typed), typed);
          if (refused === null) throw error;
        }
      })
      .then((ok) => {
        if (!ok) return;
        if (refused !== null) setRelateError(refused);
        else if (relateInput() === shown) setRelateInput("");
      });
  };

  /** A refused relate in words; null for errors the panel's notice reports. */
  const relateRefusal = (error: unknown, typed: string, task: TypedTask): string | null => {
    if (errorCode(error) === "not_found") return `There is no task ${typed}.`;
    if (errorReason(error) === "too_many_relations") return `${typed} or this task already has ${String(details(error).limit ?? MAX_RELATIONS)} related tasks, the limit.`;
    if (errorCode(error) === "invalid_request") return error instanceof Error ? error.message : `${typed} cannot be related to this task.`;
    if (isNotMember(error) && otherBoard(error, task)) return relationMembershipRefusal(typed, "relate");
    return null;
  };

  /** Whether a `not_a_member` refusal is about the other task's board, not this one (whose join prompt the panel shows). */
  const otherBoard = (error: unknown, task: TypedTask): boolean => {
    const board = details(error).board;
    return typeof board === "string" ? board !== p.boardId && board !== p.slug() : task.board !== null;
  };

  const unrelate = (item: RelatedItem): void => {
    setRelateError(null);
    let refused: string | null = null;
    void p
      .write("unrelate the tasks", setBusy, async () => {
        try {
          await p.controller.unrelate(item);
        } catch (error) {
          // The other task's board refusing is not this board's join prompt.
          const board = details(error).board;
          const other = typeof board === "string" ? board !== p.boardId && board !== p.slug() : item.board_id !== p.boardId;
          if (!isNotMember(error) || !other) throw error;
          refused = `Join ${p.boardSlug(item.board_id) ?? "the other board"} to unrelate its tasks.`;
        }
      })
      .then((ok) => {
        if (ok && refused !== null) setRelateError(refused);
        restoreItemFocus(relateButton?.isConnected ? relateButton : section?.closest<HTMLElement>(".item-panel") ?? undefined);
      });
  };

  const boardLabel = useBoardLabel();
  const otherName = (id: string): string => boardLabel(id, knownBoardName(p.rpc, id) ?? p.boardSlug(id, "name") ?? slugOf(id) ?? "") || "Another board";
  const Row = (q: { item: Omit<RelatedItem, "title"> & { title?: string }; kind: string; remove?: () => void }): JSX.Element => (
    <ColumnRow testid="rel-entry" data={{ kind: q.kind, ref: name(q.item), done: q.item.status_category === "done" }}
      disabled={busy() || frozen()} readOnly={p.readOnly()} remove={q.remove ? {
      label: redactText(`Unrelate ${name(q.item)}`), testid: "rel-remove", click: q.remove,
    } : undefined}>
      <TaskReference href={href(q.item)} reference={q.item.board_id === p.boardId ? p.slug() + name(q.item) : name(q.item)}
        title={q.item.title} board={q.item.board_id === p.boardId ? undefined : otherName(q.item.board_id)}
        category={q.item.status_category} status={q.item.status_category === "unknown" ? undefined : q.item.status_category} testid="rel-link" />
    </ColumnRow>
  );

  return (
    <section class="item-section" aria-label="Task relations" data-testid="relations-section" ref={section}
      hidden={!duplicateOf() && !relations().related.length && !relations().duplicates.length && !adder.open() && !duplicate.open() && !pickerFailed()}>
      <Show when={pickerFailed()}>
        <p class="notice error" role="alert" data-testid="relate-picker-failed">
          Could not load the task search. Choose Relate… or Mark as duplicate of… again to try again.
        </p>
      </Show>
      <Show when={duplicateOf()}>
        {(of) => (
          <div class="reference-group">
            <h3 class="section-head">Duplicate of</h3>
            <ul class="column-list" data-testid="rel-duplicate-of">
              <Row item={of()} kind="duplicates" />
            </ul>
            <p class="muted rel-hint">Closed as a duplicate. Move it out of the done statuses to reopen it.</p>
          </div>
        )}
      </Show>
      <Show when={relations().duplicates.length > 0}>
        <div class="reference-group">
          <h3 class="section-head">Duplicates</h3>
          <ul class="column-list" data-testid="rel-duplicates">
            <For each={duplicateRows.shown()}>{(item) => <Row item={item} kind="duplicated_by" />}</For>
          </ul>
          {duplicateRows.more()}
        </div>
      </Show>
      <Show when={relations().related.length || adder.open()}>
        <div class="reference-group">
          <SectionHeading id="item-rel-head" action={
            <Show when={!frozen()}>
              <SectionAdd label="Relate" testid="relate-open" adder={adder} button={(el) => {
                relateButton = el;
                preloadOn(el);
              }} click={toggleRelate} />
            </Show>
          }>Related</SectionHeading>
          <ul class="column-list" data-testid="rel-related">
            <For each={relatedRows.shown()}>{(item) => <Row item={item} kind="related" remove={() => unrelate(item)} />}</For>
          </ul>
          {relatedRows.more()}
        </div>
      </Show>
      <Show when={editor()}>
        {(loaded) => {
          const Editor = loaded();
          return <Editor panel={p} duplicate={duplicate} busy={busy} setBusy={setBusy}
            Picker={Picker} card={card} name={name} otherBoard={otherBoard}
            typedName={typedName} picked={picked} notSelf={notSelf} />;
        }}
      </Show>
      <Show when={adder.open()}>
        <form class="link-form rel-form" hidden={p.readOnly()} data-testid="relate-form" data-draft ref={adder.form} onSubmit={relate} onKeyDown={(e) => adder.onKeyDown(e)}>
          <Picker
            label="Relate a task"
            exclude={(task) => notSelf(task) || relations().related.some((item) => item.id === task.id)}
            value={relateInput}
            onValue={(text) => {
              setRelateInput(text);
              setRelateError(null);
            }}
            // A search result picked clears the field at once (as in Linear) and relates the
            // task; a typed reference ("Add #12") stays until it is related, so a refusal reads over it.
            onPick={(ref, task) => {
              if (busy()) return;
              if (task) setRelateInput("");
              const shown = picked(ref, task);
              const submitted = pickedTaskRef(shown, task, p.boardId, p.addressBoard);
              relate(undefined, submitted, submitted === shown ? undefined : shown);
            }}
            invalid={relateError() !== null}
            testid="relate-input"
          />
          {/* Only for a typed reference: title text is picked from the list (the pick is the action). */}
          <Button size="sm" type="submit" testid="relate-add" disabled={busy() || frozen() || !picker()?.looksLikeRef(relateInput())}>
            {busy() ? "Saving…" : "Relate"}
          </Button>
        </form>
      </Show>
      <Show when={relateError()}>
        {(message) => (
          <p class="notice error pr-invalid" role="alert" data-testid="relate-invalid">
            {redactText(message())}
          </p>
        )}
      </Show>
    </section>
  );
}
