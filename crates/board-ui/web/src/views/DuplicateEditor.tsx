import { createSignal, For, Show, type Component, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import { redactText } from "../safeLinks";
import type { ItemPickerProps } from "./ItemPicker";
import type { AddForm } from "./addForm";
import type { ItemCard, MarkDuplicateResult } from "../api/types";
import { parseTask, pickedTaskRef, repointRefusal, type TypedTask } from "../relations";
import { duplicateFeedback, type MarkError } from "./relationPicker";
import type { RelationsProps } from "./Relations";

export { ItemPicker, looksLikeRef } from "./ItemPicker";

function details(error: unknown): Record<string, unknown> {
  const value = typeof error === "object" && error !== null ? (error as { details?: unknown }).details : undefined;
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
}


/** The duplicate form is needed only after opening the task picker. */
export function DuplicateEditor(q: {
  panel: RelationsProps;
  duplicate: AddForm;
  busy: () => boolean;
  setBusy: (value: boolean) => void;
  Picker: Component<Pick<ItemPickerProps, "label" | "exclude" | "value" | "onValue" | "onPick" | "invalid" | "testid">>;
  card: () => ItemCard | null;
  name: (item: { board_id: string; number: number }) => string;
  otherBoard: (error: unknown, task: TypedTask) => boolean;
  typedName: (task: TypedTask) => string;
  picked: (ref: string, task?: ItemCard) => string;
  notSelf: (task: ItemCard) => boolean;
}): JSX.Element {
  const { panel: p, duplicate, busy, setBusy, Picker, card, name, otherBoard, typedName, picked, notSelf } = q;
  const frozen = p.frozen;
  const marking = duplicate.open;
  const [markInput, setMarkInput] = createSignal("");
  let markPicked: string | undefined;
  const [repoint, setRepoint] = createSignal(false);
  /** A refused mark in words, with the task to retry with when the refusal names one (a chain). */
  const [markError, setMarkError] = createSignal<MarkError>(null);
  const [markDone, setMarkDone] = createSignal<string[] | null>(null);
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
    const { markRefusal, summary } = duplicateFeedback(p, { name, details, otherBoard, markError, setMarkError });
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
          duplicate.close();
        }
      });
  };

  return (
    <>
      <Show when={markDone()}>
        {(lines) => (
          <div class="notice" role="status" data-testid="mark-done">
            <For each={lines()}>{(line) => <div>{redactText(line)}</div>}</For>
          </div>
        )}
      </Show>
      <Show when={marking()}>
        <form class="link-form rel-form" hidden={p.readOnly()} data-testid="mark-form" data-draft ref={duplicate.form} onSubmit={(e) => mark(e)}
          onKeyDown={(e) => duplicate.onKeyDown(e)}>
          <Picker
            label="The task this one duplicates"
            exclude={notSelf}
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
            testid="mark-input"
          />
          <label class="rel-check">
            <input type="checkbox" data-testid="mark-repoint" checked={repoint()} onChange={(e) => setRepoint(e.currentTarget.checked)} />
            Move dependents to the canonical task
          </label>
          <Button variant={frozen() ? "secondary" : "primary"} size="sm" type="submit" testid="mark-submit" disabled={busy() || frozen() || markInput().trim() === ""}>
            {busy() ? "Marking…" : "Mark duplicate"}
          </Button>
          <Button size="sm" onClick={() => duplicate.close()}>Cancel</Button>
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
    </>
  );
}
