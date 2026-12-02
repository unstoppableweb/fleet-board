// ConfirmDialog (docs/design/feedback.md, "Confirmations"): every
// confirmation. A question naming the object as the title, one sentence of
// what happens next, Cancel (Esc) then the action repeating the verb:
// `destructive` only when something is lost for good, else `primary`. A
// non-destructive dialog focuses its action (Enter runs it); a destructive
// one focuses Cancel, so Enter never deletes. While the action runs, the
// dialog cannot be dismissed. Esc closes the dialog only, never a panel
// under it. Focus is trapped and returns to what opened it (or `returnFocus`
// when that has left the document). Inside a popover it is that popover's
// child layer, so pressing it never counts as an outside press.
import { createEffect, onCleanup, Show, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import { Button } from "./Button";
import { uid } from "./ids";
import { LayerProvider, useLayer } from "./layers";
import "./dialog.css";

export interface ConfirmDialogProps {
  open: boolean;
  title: string;
  children: JSX.Element;
  /** The action's label: the verb (Reassign, Delete). */
  action: string;
  /** While the action runs: its label (Reassigning…). */
  busyAction?: string;
  destructive?: boolean;
  busy?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
  /** Where focus goes on close when what opened it has left the document (a menu row). */
  returnFocus?: () => HTMLElement | undefined;
  testid?: string;
  /** The buttons' test ids (tests and agents driving the UI). */
  actionTestid?: string;
  cancelTestid?: string;
  /** `data-*` attributes on the dialog (its state for tests), without the `data-` prefix. */
  data?: Readonly<Record<string, string>>;
}

export function ConfirmDialog(props: ConfirmDialogProps): JSX.Element {
  return (
    <Show when={props.open}>
      <Dialog {...props} />
    </Show>
  );
}

function Dialog(props: ConfirmDialogProps): JSX.Element {
  const titleId = uid("dialog-title");
  const bodyId = uid("dialog-body");
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
  let box: HTMLDivElement | undefined;
  let cancel: HTMLButtonElement | undefined;
  let confirm: HTMLButtonElement | undefined;
  onCleanup(() => (opener?.isConnected === true ? opener : props.returnFocus?.())?.focus());
  // A child of the layer it renders in (a popover with a destructive action): a press on
  // the dialog or its scrim is then inside that popover, never an outside press.
  const layer = useLayer();
  // Focus stays inside: a press on the scrim takes no focus, a press on the dialog's own
  // surface focuses the dialog (tabindex -1), and focus that lands outside anyway (a
  // script, a click-through) comes back to the dialog's first choice.
  const home = (): void => (props.destructive === true ? cancel : confirm)?.focus();
  const onFocusIn = (e: FocusEvent): void => {
    if (box !== undefined && e.target instanceof Node && !box.contains(e.target)) home();
  };
  document.addEventListener("focusin", onFocusIn);
  onCleanup(() => document.removeEventListener("focusin", onFocusIn));
  createEffect(() => queueMicrotask(() => home()));
  const onKeyDown = (e: KeyboardEvent): void => {
    if (e.key === "Escape") {
      // This dialog only: never the panel under it.
      e.preventDefault();
      e.stopPropagation();
      if (props.busy !== true) props.onCancel();
      return;
    }
    if (e.key !== "Tab" || box === undefined) return;
    const focusable = [...box.querySelectorAll<HTMLElement>("button:not([disabled])")];
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (first === undefined || last === undefined) return;
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  };
  return (
    <Portal>
      <div class="ui-scrim" data-ui-layer={layer} onPointerDown={(e) => e.preventDefault()} />
      <div
        ref={(el) => {
          box = el;
          for (const [key, value] of Object.entries(props.data ?? {})) el.setAttribute(`data-${key}`, value);
        }}
        class="ui-dialog"
        data-ui-layer={layer}
        tabindex={-1}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={bodyId}
        data-testid={props.testid}
        onKeyDown={onKeyDown}
      >
        <h2 class="ui-dialog-title" id={titleId}>
          {props.title}
        </h2>
        <div class="ui-dialog-body" id={bodyId}>
          <LayerProvider layer={layer}>{props.children}</LayerProvider>
        </div>
        <div class="ui-dialog-actions">
          <Button size="sm" ref={(el) => (cancel = el)} testid={props.cancelTestid} disabled={props.busy === true} shortcut="Escape" onClick={() => props.onCancel()}>
            Cancel
          </Button>
          <Button size="sm" ref={(el) => (confirm = el)} testid={props.actionTestid} variant={props.destructive === true ? "destructive" : "primary"} busy={props.busy} onClick={() => props.onConfirm()}>
            {props.busy === true ? (props.busyAction ?? `${props.action}…`) : props.action}
          </Button>
        </div>
      </div>
    </Portal>
  );
}
