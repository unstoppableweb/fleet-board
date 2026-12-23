import { createEffect, onCleanup, type JSX } from "solid-js";
import { lazyPanel } from "./lazy";
import type { DropMessageProps } from "./DropMessage";

type PromptProps = DropMessageProps & { notify: (message: string) => void };

function LoadingDropMessage(props: PromptProps): JSX.Element {
  let dialog!: HTMLDialogElement;
  createEffect(() => props.hidden ? dialog.close() : dialog.showModal());
  const cancel = (event: Event): void => {
    event.preventDefault();
    props.cancel();
  };
  // The shortcut registry checks the explicit dialog role.
  return (
    <dialog ref={dialog} class="dialog" role="dialog" aria-modal={!props.hidden || undefined}
      aria-label="Move card" data-testid="drop-message" onCancel={cancel}>
      <p role="status">Loading move message…</p>
      <button type="button" class="tool" data-testid="drop-message-cancel" onClick={cancel}>Cancel</button>
    </dialog>
  );
}

const loadDropMessage = lazyPanel<PromptProps>(
  () => import("./DropMessage").then((module) => module.DropMessage),
  "the move message",
  (props) => {
    props.cancel();
    props.notify("Could not load the move message. Reload the page to try again.");
  },
  LoadingDropMessage,
);

export function DropMessage(props: PromptProps): JSX.Element {
  const task = props.drop.task;
  onCleanup(() => queueMicrotask(() => {
    if (document.activeElement === document.body) document.querySelector<HTMLElement>(`[data-task="${CSS.escape(task)}"]`)?.focus();
  }));
  return loadDropMessage(props);
}
