// A section's add form behind an "Add" button in its heading, as
// Fields and Links already do and as Linear's sidebar does: an empty section takes
// one line. The button shows the form with the focus in its input; the form stays
// open after an add, so several go in a row; Escape in the form (a field's own
// Escape, such as an open result list, comes first) hides it and gives the focus
// back to the button, and never closes the panel under it (`data-draft` on the form).
import { createSignal, type Accessor } from "solid-js";

export interface AddForm {
  open: Accessor<boolean>;
  toggle: () => void;
  /**
   * Opens the form, and moves the focus into its input only when no other live
   * element has it: a form opened late (after a lazy load) must not take the
   * focus from where the viewer moved on to.
   */
  openPolitely: () => void;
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
  const show = (on: boolean, politely = false): void => {
    setOpen(on);
    queueMicrotask(() => {
      if (!on) return (button?.disabled ? button.closest<HTMLElement>(".item-panel") : button)?.focus();
      const at = document.activeElement;
      if (politely && at !== null && at !== document.body && at.isConnected) return;
      form?.querySelector<HTMLInputElement>("input")?.focus();
    });
  };
  return {
    open,
    toggle: () => show(!open()),
    openPolitely: () => show(true, true),
    button: (el) => (button = el),
    form: (el) => (form = el),
    onKeyDown: (e) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      e.preventDefault();
      show(false);
    },
  };
}
