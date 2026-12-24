// The item panel's "Fields" section (manifest feature `item.fields`): the
// item's free-form `key → value` fields (launch metadata such as
// `fleet.session`), with add, edit and remove through `update_item`
// `set_fields` / `unset_fields`. Keys and values are agent-written text,
// rendered through JSX text nodes, never markdown or HTML, and shown with no
// sign-in token (`redactText`); the writes use the raw key and value. Editing
// a value starts from its projection (`tokenProjection.ts`): a token shows as
// a marker, and a save puts each marker left back as its token.
//
// The panel loads this section when the item has a field or the viewer
// chooses "Add field".
import { createSignal, For, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import { onItemAction, type ItemActionRequest } from "./itemActions";
import { addForm, SectionAdd } from "./addForm";
import { uid } from "../ui/ids";
import { fieldEntries, fieldKeyError, fieldSetError, fieldValueError, MAX_FIELD_KEY_LEN, MAX_FIELD_VALUE_CHARS } from "../itemFields";
import { errorCode, FieldChangedError, type ItemController } from "../store/itemController";
import { redactText } from "../safeLinks";
import { CloseIcon } from "../ui/icons";
import { projectTokens, type Projection } from "../tokenProjection";
import { TokenNote } from "./TokenNote";

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

/** A refusal the section shows inline (the draft kept): the daemon's `invalid_request` or a field changed meanwhile. */
function inlineRefusal(error: unknown): string | null {
  if (error instanceof FieldChangedError) {
    return error.current === undefined
      ? redactText(`${error.key} was removed meanwhile.`)
      : redactText(`${error.key} changed meanwhile; it is now “${error.current}”.`);
  }
  if (errorCode(error) === "invalid_request") return error instanceof Error ? error.message : "invalid field";
  return null;
}

export function ItemFieldsSection(p: {
  controller: ItemController;
  track: () => void;
  write: Write;
  frozen: () => boolean;
  action: ItemActionRequest;
}): JSX.Element {
  const [busy, setBusy] = createSignal(false);
  const adder = addForm();
  const adding = adder.open;
  const [newKey, setNewKey] = createSignal("");
  const [newValue, setNewValue] = createSignal("");
  /** The field being edited, with the value the edit started from and that value as the editor shows it. */
  const [editing, setEditing] = createSignal<{ key: string; base: string; shown: Projection } | null>(null);
  const noteId = uid("field-tokens");
  const [draft, setDraft] = createSignal("");
  const [invalid, setInvalid] = createSignal<string | null>(null);
  const frozen = p.frozen;
  const fields = (): Record<string, string> | undefined => {
    p.track();
    return p.controller.store.card?.fields;
  };
  const prepareAdd = (): void => {
    setInvalid(null);
    setEditing(null);
  };
  onItemAction(p.action, "fields", frozen, (trigger) => {
    prepareAdd();
    adder.openPolitely(trigger);
  });
  const entries = (): Array<[string, string]> => fieldEntries(fields());
  // Rows are keyed by field key (a string, compared by value), so an
  // unrelated card update does not rebuild them and interrupt an edit.
  const keys = (): string[] => entries().map(([key]) => key);
  const valueOf = (key: string): string => fields()?.[key] ?? "";

  /** Runs a field write; an inline refusal keeps the form open, anything else is the panel's notice. */
  const send = (what: string, run: () => Promise<void>, done: () => void): void => {
    if (busy() || frozen()) return;
    setInvalid(null);
    let refused: string | null = null;
    void p
      .write(what, setBusy, async () => {
        try {
          await run();
        } catch (error) {
          refused = inlineRefusal(error);
          if (refused === null) throw error;
        }
      })
      .then((ok) => {
        if (!ok) return;
        if (refused !== null) setInvalid(refused);
        else done();
      });
  };

  const add = (e: SubmitEvent): void => {
    e.preventDefault();
    if (busy()) return;
    const key = newKey().trim();
    const value = newValue();
    const held = fields();
    const refusal = fieldSetError(held, key, value);
    if (refusal !== null) {
      setInvalid(refusal);
      return;
    }
    // A key that exists already is an edit of the value shown.
    const expected = held?.[key];
    send("add the field", () => p.controller.setField(key, value, expected), () => {
      setNewKey("");
      setNewValue("");
      adder.close();
    });
  };

  const startEdit = (key: string, value: string): void => {
    setInvalid(null);
    adder.close(false);
    const shown = projectTokens(value);
    setEditing({ key, base: value, shown });
    setDraft(shown.text);
  };

  const save = (e: SubmitEvent): void => {
    e.preventDefault();
    const edit = editing();
    if (edit === null || busy()) return;
    const value = edit.shown.restore(draft());
    const refusal = fieldValueError(value);
    if (refusal !== null) {
      setInvalid(refusal);
      return;
    }
    send("save the field", () => p.controller.setField(edit.key, value, edit.base), () => setEditing(null));
  };

  const remove = (key: string, value: string): void => {
    send("remove the field", () => p.controller.unsetField(key, value), () => {
      if (editing()?.key === key) setEditing(null);
    });
  };

  return (
    <section class="item-section" aria-labelledby="item-fields-head" data-testid="fields-section" hidden={entries().length === 0 && !adding()}>
      <div class="section-head">
        <h3 id="item-fields-head">
          Fields <span class="muted" data-testid="fields-count">{entries().length}</span>
        </h3>
        <span class="spacer" />
        <Show when={!frozen() && entries().length > 0}>
          <SectionAdd label="Add field" testid="field-add" adder={adder} click={() => { prepareAdd(); adder.toggle(); }} />
        </Show>
      </div>
      <Show when={entries().length > 0}>
        <ul class="item-fields" data-testid="item-fields">
          <For each={keys()}>
            {(key) => (
              <li class="field-entry" data-testid="field-entry" data-key={redactText(key)}>
                <span class="field-key" data-testid="field-key">
                  {redactText(key)}
                </span>
                <Show
                  when={editing()?.key === key}
                  fallback={
                    <>
                      <span class="field-value" data-testid="field-value" title={redactText(valueOf(key))}>
                        {redactText(valueOf(key))}
                      </span>
                      <Button size="sm" class="field-edit" aria-label={redactText(`Edit field ${key}`)} testid="field-edit" disabled={busy() || frozen()} onClick={() => startEdit(key, valueOf(key))}>
                        Edit
                      </Button>
                    </>
                  }
                >
                  <form class="link-form field-edit-form" data-testid="field-edit-form" onSubmit={save}>
                    <input
                      type="text"
                      aria-label={redactText(`Value of ${key}`)}
                      aria-describedby={(editing()?.shown.hidden ?? 0) > 0 ? noteId : undefined}
                      data-testid="field-edit-value"
                      maxLength={MAX_FIELD_VALUE_CHARS * 2}
                      aria-invalid={invalid() !== null}
                      value={draft()}
                      onInput={(e) => {
                        setDraft(e.currentTarget.value);
                        setInvalid(null);
                      }}
                    />
                    <Button variant={frozen() ? "secondary" : "primary"} size="sm" type="submit" testid="field-save" disabled={busy() || frozen() || draft().trim() === ""}>
                      {busy() ? "Saving…" : "Save"}
                    </Button>
                    <Button variant="secondary" size="sm" testid="field-cancel" onClick={() => {
                        setEditing(null);
                        setInvalid(null);
                      }}>
                      Cancel
                    </Button>
                  </form>
                  <TokenNote id={noteId} hidden={editing()?.shown.hidden ?? 0} />
                </Show>
                <button
                  type="button"
                  class="chip-x"
                  aria-label={redactText(`Remove field ${key}`)}
                  data-testid="field-remove"
                  disabled={busy() || frozen()}
                  onClick={() => remove(key, valueOf(key))}
                >
                  <CloseIcon />
                </button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={adding()}>
        <form class="link-form field-form" data-testid="field-form" data-draft ref={adder.form} onSubmit={add} onKeyDown={(e) => adder.onKeyDown(e)}>
          <input
            type="text"
            class="field-key-input"
            aria-label="Field key"
            placeholder="key (e.g. fleet.session)"
            data-testid="field-key-input"
            maxLength={MAX_FIELD_KEY_LEN}
            spellcheck={false}
            autocapitalize="off"
            aria-invalid={invalid() !== null && fieldKeyError(newKey().trim()) !== null}
            value={newKey()}
            onInput={(e) => {
              setNewKey(e.currentTarget.value);
              setInvalid(null);
            }}
          />
          <input
            type="text"
            class="field-value-input"
            aria-label="Field value"
            placeholder="value"
            data-testid="field-value-input"
            maxLength={MAX_FIELD_VALUE_CHARS * 2}
            value={newValue()}
            onInput={(e) => {
              setNewValue(e.currentTarget.value);
              setInvalid(null);
            }}
          />
          <Button variant={frozen() ? "secondary" : "primary"} size="sm" type="submit" testid="field-save-new" disabled={busy() || frozen() || newKey().trim() === "" || newValue().trim() === ""}>
            {busy() ? "Saving…" : "Add"}
          </Button>
          <Button variant="secondary" size="sm" onClick={() => {
              adder.close();
              setInvalid(null);
            }}>
            Cancel
          </Button>
        </form>
      </Show>
      <Show when={invalid()}>
        {(message) => (
          <p class="notice error field-invalid" role="alert" data-testid="field-invalid">
            {redactText(message())}
          </p>
        )}
      </Show>
    </section>
  );
}

export default ItemFieldsSection;
