import { createEffect, onCleanup, type JSX } from "solid-js";
import { lazyPanel } from "./lazy";
import type { DropMessageProps } from "./DropMessage";

type PromptProps = DropMessageProps & { notify: (message: string) => void };

function LoadingDropMessage(props: PromptProps): JSX.Element {
  let cancel!: HTMLButtonElement;
  createEffect(() => { if (!props.hidden) cancel.focus(); });
  return (
    <div class="dialog-backdrop" hidden={props.hidden} inert={props.hidden}>
      <div class="dialog" role="dialog" aria-modal={!props.hidden || undefined}
        aria-label="Move card" data-testid="drop-message" onKeyDown={(event) => {
          if (event.key === "Tab") event.preventDefault();
          if (event.key === "Escape") {
            event.preventDefault();
            props.cancel();
          }
        }}>
        <p role="status">Loading move message…</p>
        <button ref={cancel} type="button" class="tool" data-testid="drop-message-cancel" onClick={() => props.cancel()}>Cancel</button>
      </div>
    </div>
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
