import { onCleanup, type JSX } from "solid-js";
import { lazyPanel } from "./lazy";
import type { DropMessageProps } from "./DropMessage";

type PromptProps = DropMessageProps & { notify: (message: string) => void };

const loadDropMessage = lazyPanel<PromptProps>(
  () => import("./DropMessage").then((module) => module.DropMessage),
  "the move message",
  (props) => {
    props.cancel();
    props.notify("Could not load the move message. Reload the page to try again.");
  },
);

export function DropMessage(props: PromptProps): JSX.Element {
  const task = props.drop.task;
  onCleanup(() => queueMicrotask(() => {
    if (document.activeElement === document.body) document.querySelector<HTMLElement>(`[data-task="${CSS.escape(task)}"]`)?.focus();
  }));
  return loadDropMessage(props);
}
