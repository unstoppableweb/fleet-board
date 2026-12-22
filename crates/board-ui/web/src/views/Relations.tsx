// The item panel's "Relations" section (tasks only; manifest feature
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
import { createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import type { AgentRef, ItemCard, MarkDuplicateResult, RelatedItem, Rpc } from "../api/types";
import { MAX_RELATIONS } from "../api/types";
import { itemHash } from "../route";
import { parseTask, pickedTaskRef, readRelatedItem, relatedRef, relationMembershipRefusal, repointRefusal, type TypedTask } from "../relations";
import { conflictOwner, errorCode, errorReason, isNotMember, type ItemController } from "../store/itemController";
import type { ItemPickerProps } from "./ItemPicker";
import { withStyles } from "../lazyStyles";
import { redactText } from "../safeLinks";
import "./panelStyles";
import { capped } from "./capped";
import type { AddForm } from "./addForm";
import { CloseIcon } from "../ui/icons";

const looksLikeRef = (text: string): boolean => /^(?:#?\d+|[\w-]+#\d+)$/.test(text.trim());

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

export interface RelationsProps {
  controller: ItemController;
  track: () => void;
  write: Write;
  frozen: () => boolean;
  /** The "Relate…" form's toggle (`addForm`), made by the panel: an import here would tie this chunk to the panel's. */
  adder: AddForm;
  /** This board's slug and id. */
  slug: () => string;
  addressBoard?: string;
  boardId: string;
  /** Another board's slug, when known. */
  boardSlug: (board: string) => string | undefined;
  /** This task's number. */
  number: number;
  /** The daemon has `task.cross_board_dependencies`: dependents may move to another board's canonical. */
  crossBoard?: boolean;
  /** The daemon has `item.title_search`: without it the pickers take typed references only. */
  titleSearch?: boolean;
  /** For the pickers' title search. */
  rpc: Rpc;
  /** Rows a list shows before "Show N more" (the task page's gutter); none: every row. */
  cap?: number;
}

function details(error: unknown): Record<string, unknown> {
  const value = typeof error === "object" && error !== null ? (error as { details?: unknown }).details : undefined;
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
}

const NOT_SUBSCRIBED: Record<string, string> = {
  limit: "the subscriber limit",
  not_a_member: "not a member of its board",
  inactive: "inactive",
};

const agents = (list: readonly { agent: AgentRef; reason?: string }[] | readonly AgentRef[]): string =>
  list.map((entry) => ("agent" in entry ? `@${entry.agent.name}${entry.reason ? ` (${NOT_SUBSCRIBED[entry.reason] ?? entry.reason})` : ""}` : `@${entry.name}`)).join(", ");

/**
 * The task picker (`ItemPicker`, with the combobox and the title search) is
 * loaded on demand: a typical task open shows the relations
 * but adds none. Pointing at or focusing "Relate…" or "Mark as duplicate of…"
 * starts the load, and a form opens once the picker is there. One load serves
 * every panel; a failed load is forgotten, so the next try imports again.
 */
type PickerModule = typeof import("./ItemPicker");
let pickerModule: PickerModule | undefined;
let pickerPending: Promise<PickerModule> | undefined;

function loadPicker(): Promise<PickerModule> {
  pickerPending ??= withStyles(() => import("./ItemPicker")).then(
    (module) => (pickerModule = module),
    (error: unknown) => {
      pickerPending = undefined;
      throw error;
    },
  );
  return pickerPending;
}

export default function RelationsSection(p: RelationsProps): JSX.Element {
  const [busy, setBusy] = createSignal(false);
  const [relateInput, setRelateInput] = createSignal("");
  const adder = p.adder;
  const [relateError, setRelateError] = createSignal<string | null>(null);
  const [marking, setMarking] = createSignal(false);
  const [markInput, setMarkInput] = createSignal("");
  let markPicked: string | undefined;
  const [repoint, setRepoint] = createSignal(false);
  /** A refused mark in words, with the task to retry with when the refusal names one (a chain). */
  const [markError, setMarkError] = createSignal<{ text: string; retry?: { task: TypedTask; label: string } } | null>(null);
  const [markDone, setMarkDone] = createSignal<string[] | null>(null);
  /** The picker's module once loaded; a form shows only with it. */
  const [picker, setPicker] = createSignal<PickerModule | undefined>(pickerModule);
  const [pickerFailed, setPickerFailed] = createSignal(false);
  let alive = true;
  /** The section, for the outside press and the focus that leaves it while an open waits for the picker. */
  let section: HTMLElement | undefined;
  /** The two buttons that open a form, to give the focus back to one when its open is cancelled. */
  let relateButton: HTMLElement | undefined;
  let markButton: HTMLElement | undefined;
  /** Ends the open that waits for the picker, if one does. */
  let stopWaiting: (() => void) | undefined;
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
  const withPicker = (open: (focused: boolean) => void, opener: HTMLElement | undefined): void => {
    setPickerFailed(false);
    if (picker() !== undefined) return open(true);
    const asked = document.activeElement;
    // Until the picker is there, Escape, a press outside the section or focus leaving it cancels the open
    // (as the due date's does), and a cancelled open never shows its form when the picker arrives.
    stopWaiting?.();
    let waiting = true;
    let blurTimer = 0;
    const inSection = (target: EventTarget | null): boolean => target instanceof Node && section?.contains(target) === true;
    const restoreFocus = (): void => {
      const at = document.activeElement;
      if (at === null || at === document.body || at.getAttribute("data-testid") === "item-panel") opener?.focus();
    };
    const done = (): void => {
      waiting = false;
      clearTimeout(blurTimer);
      document.removeEventListener("keydown", onKey, true);
      document.removeEventListener("pointerdown", onPress, true);
      document.removeEventListener("focusout", onFocusOut, true);
      if (stopWaiting === done) stopWaiting = undefined;
    };
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      done();
      restoreFocus();
    };
    const onPress = (e: PointerEvent): void => {
      if (inSection(e.target)) return;
      done();
      setTimeout(restoreFocus, 0);
    };
    const onFocusOut = (e: FocusEvent): void => {
      if (e.relatedTarget instanceof Node && !inSection(e.relatedTarget)) done();
      if (e.relatedTarget !== null || !inSection(e.target)) return;
      clearTimeout(blurTimer);
      blurTimer = window.setTimeout(() => {
        if (!waiting || inSection(document.activeElement)) return;
        done();
        restoreFocus();
      }, 0);
    };
    stopWaiting = done;
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("pointerdown", onPress, true);
    document.addEventListener("focusout", onFocusOut, true);
    loadPicker().then(
      (module) => {
        if (!alive) return;
        setPicker(() => module);
        if (!waiting) return;
        done();
        open(document.activeElement === asked);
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
    if (adder.open()) return adder.toggle();
    withPicker((focused) => (focused ? adder.toggle() : adder.openPolitely()), relateButton);
  };
  const toggleMark = (): void => {
    if (marking()) return void setMarking(false);
    withPicker(() => setMarking(true), markButton);
  };
  const preloadOn = (el: HTMLElement): void => {
    el.addEventListener("pointerenter", preload);
    el.addEventListener("focus", preload);
  };
  /** The loaded picker; only rendered inside a form, which opens after the load. */
  const Picker = (props: ItemPickerProps): JSX.Element => (
    <Show when={picker()}>
      {(module) => {
        const Loaded = module().ItemPicker;
        return <Loaded {...props} />;
      }}
    </Show>
  );

  const frozen = p.frozen;
  const relations = () => {
    p.track();
    return p.controller.store.relations;
  };
  const duplicateRows = capped(() => relations().duplicates, () => p.cap);
  const relatedRows = capped(() => relations().related, () => p.cap);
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
      });
  };

  const mark = (e?: SubmitEvent, override?: TypedTask): void => {
    e?.preventDefault();
    if (busy() || frozen()) return;
    const typed = override ?? parseTask(markPicked ?? markInput(), p.slug(), p.addressBoard);
    if (typed === null) return void setMarkError({ text: "Enter the task this one duplicates, like #12 or board#12." });
    if (override === undefined && typed.board === null && typed.number === p.number) return void setMarkError({ text: "A task cannot duplicate itself." });
    const local = repointRefusal(typed, repoint(), p.crossBoard === true);
    if (local !== null) return void setMarkError({ text: local });
    setMarkError(null);
    setMarkDone(null);
    const owner = card()?.owner;
    const target = override === undefined && markPicked !== undefined ? markInput() : typedName(typed);
    let done: MarkDuplicateResult | null = null;
    let refused: ReturnType<typeof markError> = null;
    void p
      .write("mark the duplicate", setBusy, async () => {
        try {
          done = await p.controller.markDuplicate(typed.ref, { repointDeps: repoint(), ifOwner: owner === undefined ? null : { id: owner.id, name: owner.name } });
        } catch (error) {
          refused = markRefusal(error, target, typed);
          if (refused === null) throw error;
        }
      })
      .then((ok) => {
        if (!ok) return;
        if (refused !== null) return void setMarkError(refused);
        if (done !== null) {
          setMarkDone(summary(done));
          markPicked = undefined;
          setMarkInput("");
          setRepoint(false);
          setMarking(false);
        }
      });
  };

  /** A refused mark in words (with the task to retry with, for a chain); null for errors the panel's notice reports. */
  const markRefusal = (error: unknown, typed: string, task: TypedTask): ReturnType<typeof markError> => {
    switch (errorReason(error)) {
      case "duplicate_chain": {
        const raw = details(error).canonical;
        const canonical = readRelatedItem(raw);
        if (canonical !== undefined) {
          const label = `${name(canonical)} ${canonical.title}`;
          const board = canonical.board_id === p.boardId ? null : (p.boardSlug(canonical.board_id) ?? canonical.board_id);
          return { text: `${typed} is itself a duplicate of ${label}. Mark this task a duplicate of that one instead.`, retry: { task: { ref: canonical.id, board, number: canonical.number }, label: name(canonical) } };
        }
        // Named by id (the daemon's form): retried by id, and named once read.
        const id = typeof raw === "string" ? raw : typeof (raw as { id?: unknown } | undefined)?.id === "string" ? (raw as { id: string }).id : undefined;
        if (id !== undefined) void nameCanonical(typed, id);
        return { text: `${typed} is itself a duplicate of another task. Mark this task a duplicate of that one instead.`, ...(id !== undefined ? { retry: { task: { ref: id, board: null, number: 0 }, label: "its canonical task" } } : {}) };
      }
      case "owner_only": {
        const owner = conflictOwner(error);
        return { text: owner ? `Only @${owner.name} or a board admin can mark this task a duplicate (the board's move policy).` : "Only a board admin can mark an unowned task a duplicate on this board (the board's move policy)." };
      }
      case "owner_mismatch":
        return { text: "The task's owner changed meanwhile: check who has it, then mark it again." };
      case "too_many_relations":
        return { text: `That passes the limit of ${String(details(error).limit ?? MAX_RELATIONS)}: ${typed} has that many duplicates already, or this task has more dependents than can be moved.` };
    }
    if (errorCode(error) === "not_found") return { text: `There is no task ${typed}.` };
    if (errorCode(error) === "invalid_request") return { text: error instanceof Error ? error.message : `This task cannot be marked a duplicate of ${typed}.` };
    if (isNotMember(error) && otherBoard(error, task)) return { text: relationMembershipRefusal(typed, "duplicate") };
    return null;
  };

  /** Names a chain's canonical (given by id) once read, unless the refusal shown changed meanwhile. */
  const nameCanonical = async (typed: string, id: string): Promise<void> => {
    const canonical = await p.controller.lookupTask(id);
    const shown = markError();
    if (canonical === null || shown?.retry?.task.ref !== id) return;
    const board = canonical.board_id === p.boardId ? null : (p.boardSlug(canonical.board_id) ?? canonical.board_id);
    setMarkError({
      text: `${typed} is itself a duplicate of ${name(canonical)} ${canonical.title}. Mark this task a duplicate of that one instead.`,
      retry: { task: { ref: id, board, number: canonical.number }, label: name(canonical) },
    });
  };

  /** What a mark did, in a few lines. */
  const summary = (result: MarkDuplicateResult): string[] => {
    const of = name({ board_id: result.canonical.board_id, number: result.canonical.number });
    const lines = [`Marked as a duplicate of ${of}.`];
    if ((result.subscribed ?? []).length > 0) lines.push(`Subscribed to ${of}: ${agents(result.subscribed ?? [])}.`);
    if ((result.not_subscribed ?? []).length > 0) lines.push(`Not subscribed to ${of}: ${agents(result.not_subscribed ?? [])}.`);
    const moved = result.repointed ?? [];
    const kept = result.not_repointed ?? [];
    if (moved.length > 0) lines.push(`Moved ${moved.length === 1 ? "the dependent" : "the dependents"} ${moved.map((item) => name(item)).join(", ")} to ${of}.`);
    const cycles = kept.filter((entry) => entry.reason !== "not_a_member");
    const outside = kept.filter((entry) => entry.reason === "not_a_member");
    if (cycles.length > 0) lines.push(`Left ${cycles.map((entry) => name(entry.item)).join(", ")} depending on this task (moving would make a cycle).`);
    if (outside.length > 0) lines.push(`Left ${outside.map((entry) => name(entry.item)).join(", ")} depending on this task (moving needs membership of ${outside.length === 1 ? "its board" : "their boards"}).`);
    return lines;
  };

  const Row = (q: { item: RelatedItem | { id: string; board_id: string; number: number; title?: string }; kind: string; remove?: () => void }): JSX.Element => (
    <li class="dep-entry" data-testid="rel-entry" data-kind={q.kind} data-ref={name(q.item)} data-done={"status_category" in q.item && q.item.status_category === "done" ? "true" : "false"}>
      <a class="dep-link" href={href(q.item)} data-testid="rel-link">
        {redactText(`${name(q.item)} ${q.item.title ?? ""}`)}
      </a>
      <Show when={"status_category" in q.item ? q.item.status_category : undefined}>
        {(category) => (
          <span class="status-chip" data-category={category()}>
            {category()}
          </span>
        )}
      </Show>
      <span class="spacer" />
      <Show when={q.remove}>
        {(remove) => (
          <button type="button" class="chip-x" aria-label={`Unrelate ${name(q.item)}`} data-testid="rel-remove" disabled={busy() || frozen()} onClick={() => remove()()}>
            <CloseIcon />
          </button>
        )}
      </Show>
    </li>
  );

  return (
    <section class="item-section" aria-labelledby="item-rel-head" data-testid="relations-section" ref={section}>
      <div class="section-head">
        <h3 id="item-rel-head">Relations</h3>
        <span class="spacer" />
        <Button
          variant="secondary"
          size="sm"
          testid="relate-open"
          ref={(el) => {
            relateButton = el;
            adder.button(el);
            preloadOn(el);
          }}
          aria-expanded={adder.open()}
          disabled={frozen()}
          onClick={toggleRelate}
        >
          Relate…
        </Button>
        <Button
          size="sm"
          testid="mark-duplicate"
          ref={(el) => {
            markButton = el;
            preloadOn(el);
          }}
          aria-expanded={marking()}
          disabled={frozen()}
          onClick={toggleMark}
        >
          Mark as duplicate of…
        </Button>
      </div>
      <Show when={pickerFailed()}>
        <p class="notice error" role="alert" data-testid="relate-picker-failed">
          Could not load the task search. Choose Relate… or Mark as duplicate of… again to try again.
        </p>
      </Show>
      <Show when={duplicateOf()}>
        {(of) => (
          <>
            <p class="rel-group">Duplicates</p>
            <ul class="item-deps" data-testid="rel-duplicate-of">
              <Row item={of()} kind="duplicates" />
            </ul>
            <p class="muted rel-hint">Closed as a duplicate. Move it out of the done statuses to reopen it.</p>
          </>
        )}
      </Show>
      <Show when={relations().duplicates.length > 0}>
        <p class="rel-group">Is duplicated by</p>
        <ul class="item-deps" data-testid="rel-duplicates">
          <For each={duplicateRows.shown()}>{(item) => <Row item={item} kind="duplicated_by" />}</For>
        </ul>
        {duplicateRows.more()}
      </Show>
      <Show when={relations().related.length > 0}>
        <p class="rel-group">Is related to</p>
        <ul class="item-deps" data-testid="rel-related">
          <For each={relatedRows.shown()}>{(item) => <Row item={item} kind="related" remove={() => unrelate(item)} />}</For>
        </ul>
        {relatedRows.more()}
      </Show>
      <Show when={markDone()}>
        {(lines) => (
          <div class="notice" role="status" data-testid="mark-done">
            <For each={lines()}>{(line) => <div>{redactText(line)}</div>}</For>
          </div>
        )}
      </Show>
      <Show when={marking()}>
        <form class="link-form rel-form" data-testid="mark-form" onSubmit={(e) => mark(e)}>
          <Picker
            rpc={p.rpc}
            titleSearch={p.titleSearch === true}
            label={`The task this one duplicates: ${p.titleSearch ? "search by title, or " : ""}#12 or board#12`}
            placeholder={`${p.titleSearch ? "Search by title, " : ""}#12 or board#12`}
            preferBoard={() => p.boardId}
            kind="task"
            exclude={notSelf}
            slugOf={slugOf}
            statusName={statusName}
            value={markInput}
            onValue={(text) => {
              markPicked = undefined;
              setMarkInput(text);
              setMarkError(null);
            }}
            // A pick fills the field: marking closes this task, so "Mark duplicate" (with its
            // "Move dependents" choice) still confirms it.
            onPick={(ref, task) => {
              const shown = picked(ref, task);
              const submitted = pickedTaskRef(shown, task, p.boardId, p.addressBoard);
              markPicked = submitted === shown ? undefined : submitted;
              setMarkInput(shown);
            }}
            invalid={markError() !== null}
            // Never while saving: a disabled field would drop the focus of a keyboard pick.
            disabled={frozen()}
            maxLength={160}
            testid="mark-input"
          />
          <label class="rel-check">
            <input type="checkbox" data-testid="mark-repoint" checked={repoint()} onChange={(e) => setRepoint(e.currentTarget.checked)} />
            Move dependents to the canonical task
          </label>
          <Button variant={frozen() ? "secondary" : "primary"} size="sm" type="submit" testid="mark-submit" disabled={busy() || frozen() || markInput().trim() === ""}>
            {busy() ? "Marking…" : "Mark duplicate"}
          </Button>
          <Show when={card()?.owner}>
            {(owner) => <p class="muted rel-hint">{redactText(`This closes the task and releases @${owner().name}'s claim; subscribers follow the canonical task.`)}</p>}
          </Show>
        </form>
      </Show>
      <Show when={markError()}>
        {(refusal) => (
          <p class="notice error pr-invalid" role="alert" data-testid="mark-invalid">
            {redactText(refusal().text)}
            <Show when={refusal().retry}>
              {(retry) => (
                <>
                  {" "}
                  <Button variant="secondary" size="sm" testid="mark-retry" disabled={busy() || frozen()} onClick={() => mark(undefined, retry().task)}>
                    Mark as a duplicate of {retry().label}
                  </Button>
                </>
              )}
            </Show>
          </p>
        )}
      </Show>
      <Show when={adder.open()}>
        <form class="link-form rel-form" data-testid="relate-form" data-draft ref={adder.form} onSubmit={relate} onKeyDown={(e) => adder.onKeyDown(e)}>
          <Picker
            rpc={p.rpc}
            titleSearch={p.titleSearch === true}
            label={`Relate a task: ${p.titleSearch ? "search by title, or " : ""}#12 or board#12`}
            placeholder={`${p.titleSearch ? "Search by title, " : ""}#12 or board#12`}
            preferBoard={() => p.boardId}
            kind="task"
            exclude={(task) => notSelf(task) || relations().related.some((item) => item.id === task.id)}
            slugOf={slugOf}
            statusName={statusName}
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
            // Never while saving: a disabled field would drop the focus of a keyboard pick.
            disabled={frozen()}
            maxLength={160}
            testid="relate-input"
          />
          {/* Only for a typed reference: title text is picked from the list (the pick is the action). */}
          <Button size="sm" type="submit" testid="relate-add" disabled={busy() || frozen() || !looksLikeRef(relateInput())}>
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
