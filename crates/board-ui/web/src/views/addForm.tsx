// A section's add form behind an "Add" button in its heading, as
// Fields and Links already do and as Linear's sidebar does: an empty section takes
// one line. The button shows the form with the focus in its input; the form stays
// open after an add, so several go in a row; Escape in the form (a field's own
// Escape, such as an open result list, comes first) hides it and gives the focus
// back to the button, and never closes the panel under it (`data-draft` on the form).
import { createRenderEffect, createSignal, Show, type Accessor, type JSX } from "solid-js";
import { IconButton } from "../ui/Button";
import { CloseIcon, PlusIcon } from "../ui/icons";
import { isComposing } from "../ui/layers";
import { passRemovalEscape } from "./itemActions";

export interface AddForm {
  open: Accessor<boolean>;
  toggle: () => void;
  /**
   * Opens the form, and moves the focus into its input only when no other live
   * element has it: a form opened late (after a lazy load) must not take the
   * focus from where the viewer moved on to.
   */
  openPolitely: (trigger?: HTMLElement) => void;
  close: (restore?: boolean) => void;
  /** The heading's button. */
  button: (el: HTMLButtonElement) => void;
  /** The form, for its first input. */
  form: (el: HTMLFormElement) => void;
  /**
   * Bind it with an inline arrow (`onKeyDown={(e) => adder.onKeyDown(e)}`): a bare
   * reference compiles to Solid's `addEventListener` helper, which the first load
   * does not otherwise ship, so the entry would grow to export it.
   */
  onKeyDown: (e: KeyboardEvent) => void;
}

export function addForm(): AddForm {
  const [open, setOpen] = createSignal(false);
  let button: HTMLButtonElement | undefined;
  let form: HTMLFormElement | undefined;
  let opener: HTMLElement | undefined;
  const show = (on: boolean, politely = false, trigger?: HTMLElement): void => {
    if (on) opener = trigger;
    const back = opener ?? button;
    setOpen(on);
    queueMicrotask(() => {
      if (open() !== on) return;
      const at = document.activeElement;
      if (!on) {
        if (at !== null && at !== document.body && !form?.contains(at)) return;
        const panel = form?.closest<HTMLElement>(".item-panel") ?? back?.closest<HTMLElement>(".item-panel");
        return (back?.isConnected && !back.matches(":disabled") ? back : panel?.querySelector<HTMLElement>('[data-testid="item-actions"]') ?? panel)?.focus();
      }
      if (politely && at !== null && at !== document.body && at.isConnected && at !== trigger) return;
      form?.querySelector<HTMLInputElement>("input")?.focus();
    });
  };
  return {
    open,
    toggle: () => show(!open()),
    openPolitely: (trigger) => show(true, true, trigger),
    close: (restore = true) => restore ? show(false) : void setOpen(false),
    button: (el) => (button = el),
    form: (el) => (form = el),
    onKeyDown: (e) => {
      if (e.key !== "Escape" || e.defaultPrevented || isComposing(e)) return;
      e.preventDefault();
      show(false);
    },
  };
}

export function SectionAdd(p: {
  label: string;
  testid: string;
  adder: AddForm;
  click?: () => void;
  button?: (el: HTMLButtonElement) => void;
}): JSX.Element {
  return <IconButton size="sm" label={p.adder.open() ? "Close form" : p.label} icon={p.adder.open() ? CloseIcon : PlusIcon}
    ref={(el) => { p.adder.button(el); p.button?.(el); }} testid={p.testid} aria-expanded={p.adder.open()}
    passEscape={passRemovalEscape}
    onClick={() => (p.click ?? p.adder.toggle)()} />;
}

export function SectionHeading(p: { id?: string; children: JSX.Element; action?: JSX.Element }): JSX.Element {
  return <div class="section-head"><h3 id={p.id}>{p.children}</h3><span class="spacer" />{p.action}</div>;
}

export function SectionRemove(p: {
  label: string;
  testid?: string;
  readOnly?: boolean;
  disabled: boolean;
  onClick: () => void;
}): JSX.Element {
  return <Show when={!p.readOnly}>
    <IconButton class="row-action" size="sm" label={p.label} icon={CloseIcon} testid={p.testid}
      disabled={p.disabled} onClick={() => p.onClick()} />
  </Show>;
}

export function ColumnRow(p: {
  class?: string;
  testid: string;
  data: Record<string, string | number | boolean | undefined>;
  children: JSX.Element;
  remove?: { label: string; testid: string; click: () => void };
  disabled?: boolean;
  readOnly?: boolean;
}): JSX.Element {
  return <li ref={(el) => createRenderEffect(() => {
    for (const [key, value] of Object.entries(p.data)) {
      if (value === undefined) el.removeAttribute(`data-${key}`);
      else el.setAttribute(`data-${key}`, String(value));
    }
  })} class={p.class ? `column-row ${p.class}` : "column-row"} data-testid={p.testid}>
    {p.children}
    <Show when={p.remove}>
      {(remove) => <SectionRemove label={remove().label} testid={remove().testid} onClick={remove().click}
        disabled={p.disabled ?? false} readOnly={p.readOnly} />}
    </Show>
  </li>;
}
