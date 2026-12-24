import { createSignal, onCleanup, Show, type JSX } from "solid-js";
import { redactText } from "../safeLinks";
import { BoardsIcon } from "../ui/icons";
import { StatusGlyph } from "../ui/StatusGlyph";
import { lazyPanel } from "./lazy";

const Preview = lazyPanel(() => import("./TaskReferencePreview").then((m) => m.default), "the task preview", undefined, () => null);

export function TaskReference(p: {
  href: string;
  reference: string;
  title?: string;
  board?: string;
  category?: string;
  status?: string;
  testid: string;
}): JSX.Element {
  const title = () => redactText(p.title || p.reference);
  const reference = () => redactText(p.reference);
  const status = () => p.status ? redactText(p.status) : undefined;
  const [open, setOpen] = createSignal(false);
  let anchor!: HTMLAnchorElement;
  let timer = 0;
  const close = () => {
    clearTimeout(timer);
    setOpen(false);
  };
  const leave = () => {
    clearTimeout(timer);
    timer = window.setTimeout(close, 150);
  };
  const enter = (delay: number) => {
    clearTimeout(timer);
    timer = window.setTimeout(() => setOpen(true), delay);
  };
  onCleanup(() => clearTimeout(timer));
  return (
    <>
      <a ref={anchor} class="task-reference" href={p.href} data-testid={p.testid}
        aria-label={[reference(), title(), status()].filter(Boolean).join(" · ")}
        onPointerEnter={(e) => { if (e.pointerType !== "touch") enter(400); }}
        onPointerLeave={() => leave()}
        onFocus={(e) => { if (e.currentTarget.matches(":focus-visible")) enter(0); }}
        onBlur={() => close()}>
        <StatusGlyph category={p.category ?? "unknown"} />
        <Show when={p.board}><BoardsIcon /></Show>
        <span class="column-text">{p.board ? redactText(p.board) + " · " : ""}{title()}</span>
      </a>
      <Show when={open()}>
        <Preview anchor={anchor} reference={reference()} title={title()} category={p.category}
          status={status()} close={close} enter={() => clearTimeout(timer)} leave={leave} />
      </Show>
    </>
  );
}
