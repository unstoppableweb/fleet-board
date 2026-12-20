// The item panel's "Dependencies" section (tasks only): the tasks this one
// depends on, as `get_item` lists them (number, title, done state, a link to
// each one's panel), an input taking `#12` or `12` (sent as the item ref
// `<board-slug>#12`) and × per row (sent as the task id). Both are
// `update_item` `add_dependencies`/`remove_dependencies`, then a re-pull; a
// refused cycle or an unknown task reads as prose inline. Writes follow the
// panel's rules (`write`, disabled while a reload is pending).
//
// With `task.cross_board_dependencies` (Linear's "blocked by" an issue of
// another team): the picker (ItemPicker) searches every
// board by title, this board's matches first, and also takes `ops#12` (a
// bare number is on this board); another board's task reads `ops#12` and
// links to its panel there, and a "Blocks" list shows `get_item`'s
// `dependents` (the tasks waiting on this one, any board).
//
// A lazy chunk (the ItemPanel headroom): the panel shows a
// light heading (`DependenciesShell.tsx`) until the task has a dependency or
// a dependent, or the viewer chooses Add (`startAdding`: the form opens).
import { createResource, createSignal, For, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import type { BoardSummary, DependencyRef, Rpc } from "../api/types";
import { itemHash } from "../route";
import { cycleDependency, dependencyRef, errorCode, type ItemController } from "../store/itemController";
import { pickedTaskRef } from "../relations";
import { allBoards } from "./BoardPicker";
import { redactText } from "../safeLinks";
import { ItemPicker, looksLikeRef } from "./relationPicker";
import { capped } from "./capped";
import { addForm } from "./addForm";
import "./panelStyles";
import { CloseIcon } from "../ui/icons";
import { StatusGlyph } from "../ui/StatusGlyph";

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

/** The inline wording of a refused addition, or undefined for errors the panel's notice reports. */
function refusal(error: unknown, typed: string, self: boolean, here: boolean): string | undefined {
  const cycle = cycleDependency(error);
  if (cycle !== undefined) {
    return self ? "A task cannot depend on itself." : `${typed} already depends on this task (directly or through other tasks), so adding it would make a cycle.`;
  }
  if (errorCode(error) === "not_found") return here ? `There is no task ${typed} on this board.` : `There is no task ${typed}.`;
  if (errorCode(error) === "invalid_request") return error instanceof Error ? error.message : `${typed} cannot be a dependency.`;
  return undefined;
}

/** A dependency or dependent as named here: `#12` on this board, `ops#12` on another. */
const refName = (dep: DependencyRef): string => (dep.board ? `${dep.board.slug}#${dep.number}` : `#${dep.number}`);

export function DependenciesSection(p: {
  controller: ItemController;
  track: () => void;
  write: Write;
  slug: () => string;
  addressBoard?: string;
  boardId: string;
  number: number;
  /** The daemon has `task.cross_board_dependencies`: other boards' tasks in the picker, and "Blocks". */
  crossBoard?: boolean;
  /** The daemon has `item.title_search`: without it the picker takes typed references only. */
  titleSearch?: boolean;
  rpc: Rpc;
  /** Rows a list shows before "Show N more" (the task page's gutter); none: every row. */
  cap?: number;
  /** The shell's Add was chosen: open the form, with the focus in its input. */
  startAdding?: boolean;
}): JSX.Element {
  const [busy, setBusy] = createSignal(false);
  const [input, setInput] = createSignal("");
  const adder = addForm();
  // The shell's Add was chosen before this chunk loaded. Open the form; take the
  // focus only if it is still free (the shell's button is gone, so on <body>): a
  // viewer who moved on meanwhile keeps their place (PR #150 review run 1).
  if (p.startAdding === true) adder.openPolitely();
  const [invalid, setInvalid] = createSignal<string | null>(null);
  // The other boards for the select, read once per panel; on failure only this board is offered (`ops#12` still works).
  const [boards] = createResource(
    () => p.crossBoard === true,
    async (): Promise<BoardSummary[]> => {
      try {
        return (await allBoards({ rpc: p.rpc })).filter((b) => b.id !== p.boardId).sort((a, b) => (a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0));
      } catch {
        return [];
      }
    },
  );
  const frozen = (): boolean => {
    p.track();
    return p.controller.reloading;
  };
  const deps = (): readonly DependencyRef[] => {
    p.track();
    return p.controller.store.dependencies;
  };
  const dependents = (): readonly DependencyRef[] => {
    p.track();
    return p.controller.store.dependents;
  };
  const depRows = capped(deps, () => p.cap);
  const blockRows = capped(dependents, () => p.cap);
  const open = (): number => {
    p.track();
    return p.controller.store.card?.open_deps ?? 0;
  };
  /** This board's status of a row (another board's statuses are not loaded: its row says done or open). */
  const status = (dep: DependencyRef) => {
    p.track();
    return dep.board === undefined ? p.controller.status(dep.status_id) : undefined;
  };
  const href = (dep: DependencyRef): string => itemHash(p.addressBoard === undefined ? (dep.board?.slug ?? p.slug()) : (dep.board?.id ?? p.addressBoard), "task", dep.number);
  /** Another board's slug by id (the boards read for the picker), this board's own. */
  const slugOf = (id: string): string | undefined => (id === p.boardId ? p.slug() : boards()?.find((b) => b.id === id)?.slug);
  const add = (e: SubmitEvent): void => {
    e.preventDefault();
    addRef(input());
  };
  /** Adds a dependency named by a reference: typed (`#12`, `ops#12`) or picked by title (`board#12`). */
  const addRef = (text: string, displayed?: string): void => {
    if (busy() || text.trim() === "") return;
    // What the field showed: cleared on success only if nothing was typed since (it stays editable).
    const shown = input();
    const board = p.addressBoard ?? p.slug();
    const typed = dependencyRef(text, p.slug(), board);
    if (typed === null) {
      setInvalid(p.crossBoard ? "Enter a task number, like #12, or a task of another board, like ops#12." : "Enter a task number, like #12.");
      return;
    }
    const here = typed.slug === board;
    if (!here && !p.crossBoard) {
      setInvalid("Dependencies must be tasks on this board.");
      return;
    }
    const name = here ? `#${typed.number}` : (displayed ?? `${typed.slug}#${typed.number}`);
    setInvalid(null);
    let refused: string | null = null;
    void p
      .write("add the dependency", setBusy, async () => {
        try {
          await p.controller.addDependency(typed.ref);
        } catch (error) {
          const text = refusal(error, name, here && typed.number === p.number, here);
          if (text === undefined) throw error;
          refused = text;
        }
      })
      .then((ok) => {
        if (!ok) return;
        if (refused !== null) setInvalid(refused);
        else if (input() === shown) setInput("");
      });
  };
  const remove = (dep: DependencyRef): void => {
    setInvalid(null);
    void p.write("remove the dependency", setBusy, () => p.controller.removeDependency(dep.id));
  };
  /** One row's done state, link and status (shared by the two lists). */
  const row = (dep: DependencyRef, link: string): JSX.Element => (
    <>
      <span class="dep-state" classList={{ done: dep.done }} aria-hidden="true">
        {/* The task's own status glyph; another board's row knows only done or open. */}
        <StatusGlyph category={status(dep)?.category ?? (dep.done ? "done" : "queued")} />
      </span>
      <a class="dep-link" href={href(dep)} data-testid={link}>
        {redactText(`${refName(dep)} ${dep.title}`)}
      </a>
      <Show when={status(dep)} fallback={<span class="muted dep-done-text">{dep.done ? "done" : "open"}</span>}>
        {(s) => (
          <span class="status-chip" data-category={s().category}>
            {redactText(s().name)}
          </span>
        )}
      </Show>
      <span class="sr-only">{dep.done ? "(done)" : "(open)"}</span>
    </>
  );
  return (
    <section class="item-section" aria-labelledby="item-deps-head" data-testid="deps-section">
      <div class="section-head">
        <h3 id="item-deps-head">
          Dependencies <span class="muted" data-testid="deps-count">{deps().length}</span>
        </h3>
        <Show when={open() > 0}>
          <span class="blocked-badge" data-testid="deps-blocked">
            blocked by {open()}
          </span>
        </Show>
        <span class="spacer" />
        <Button variant="secondary" size="sm" testid="dep-open" ref={adder.button} aria-expanded={adder.open()} onClick={adder.toggle}>
          Add
        </Button>
      </div>
      <Show when={deps().length > 0}>
        <ul class="item-deps" data-testid="item-deps">
          <For each={depRows.shown()}>
            {(dep) => (
              <li class="dep-entry" data-testid="dep-entry" data-dep={dep.number} data-ref={refName(dep)} data-done={dep.done ? "true" : "false"}>
                {row(dep, "dep-link")}
                <span class="spacer" />
                <button
                  type="button"
                  class="chip-x"
                  aria-label={`Remove dependency ${refName(dep)}`}
                  data-testid="dep-remove"
                  disabled={busy() || frozen()}
                  onClick={() => remove(dep)}
                >
                  <CloseIcon />
                </button>
              </li>
            )}
          </For>
        </ul>
        {depRows.more()}
      </Show>
      <Show when={adder.open()}>
        <form class="link-form dep-form" data-testid="dep-form" data-draft ref={adder.form} onSubmit={add} onKeyDown={(e) => adder.onKeyDown(e)}>
          {/* Search by title, or type #12 / ops#12 as before. */}
          <ItemPicker
            rpc={p.rpc}
            titleSearch={p.titleSearch === true}
            label={`Add a dependency: ${p.titleSearch ? "search by title, or " : ""}a task number like ${p.crossBoard ? "#12 or ops#12" : "#12"}`}
            placeholder={`${p.titleSearch ? "Search by title, " : ""}${p.crossBoard ? "#12 or board#12" : "#12"}`}
            preferBoard={() => p.boardId}
            kind="task"
            exclude={(card) => (card.board_id === p.boardId && card.number === p.number) || (!p.crossBoard && card.board_id !== p.boardId) || deps().some((dep) => dep.id === card.id)}
            slugOf={slugOf}
            statusName={(card) => (card.board_id === p.boardId ? p.controller.status(card.status_id)?.name : undefined)}
            value={input}
            onValue={(text) => {
              setInput(text);
              setInvalid(null);
            }}
            // A search result picked clears the field at once (as in Linear), so the next
            // query starts fresh; a typed reference ("Add #12") stays until it is added, so a
            // refusal reads over it.
            onPick={(ref, card) => {
              if (busy()) return;
              if (card) setInput("");
              addRef(pickedTaskRef(ref, card, p.boardId, p.addressBoard), p.addressBoard === undefined || card === undefined ? undefined : ref);
            }}
            invalid={invalid() !== null}
            // Never while saving: a disabled field would drop the focus of a keyboard pick.
            disabled={frozen()}
            maxLength={256}
            testid="dep-input"
          />
          {/* Only for a typed reference: title text is picked from the list (the pick is the action). */}
          <Button size="sm" type="submit" testid="dep-add" disabled={busy() || frozen() || !looksLikeRef(input())}>
            {busy() ? "Saving…" : "Add"}
          </Button>
        </form>
      </Show>
      <Show when={invalid()}>
        {(message) => (
          <p class="notice error pr-invalid" role="alert" data-testid="dep-invalid">
            {message()}
          </p>
        )}
      </Show>
      {/* Like Linear's "Blocks" relations: shown only when the task blocks any. */}
      <Show when={dependents().length > 0}>
        <div class="section-head dep-blocks-head">
          <h3 id="item-blocks-head">
            Blocks <span class="muted" data-testid="blocks-count">{dependents().length}</span>
          </h3>
        </div>
        <ul class="item-deps" data-testid="item-blocks" aria-labelledby="item-blocks-head">
          <For each={blockRows.shown()}>
            {(dep) => (
              <li class="dep-entry" data-testid="blocks-entry" data-dep={dep.number} data-ref={refName(dep)} data-done={dep.done ? "true" : "false"}>
                {row(dep, "blocks-link")}
              </li>
            )}
          </For>
        </ul>
        {blockRows.more()}
      </Show>
    </section>
  );
}

export default DependenciesSection;
