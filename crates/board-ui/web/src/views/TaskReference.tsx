import { Show, type JSX } from "solid-js";
import { redactText } from "../safeLinks";
import { BoardsIcon } from "../ui/icons";
import { StatusGlyph } from "../ui/StatusGlyph";
import { Tooltip } from "../ui/Tooltip";

export function TaskReference(p: {
  href: string;
  reference: string;
  title?: string;
  board?: string;
  category?: string;
  status?: string;
  testid: string;
}): JSX.Element {
  const name = () => redactText([p.reference, p.title, p.status].filter(Boolean).join(" · "));
  return (
    <Tooltip label={name()} testid="task-reference-preview" dismissFromPage={({ target }, anchor) =>
      target !== anchor && target instanceof Element && !!target.closest("[data-ui-layer], [role=dialog], [role=alertdialog], [data-draft], [aria-expanded=true], input, textarea, select, [contenteditable]")}>
      <a class="task-reference" href={p.href} data-testid={p.testid} aria-label={name()}>
        <StatusGlyph category={p.category ?? "unknown"} />
        <Show when={p.board}><BoardsIcon /></Show>
        <span class="column-text">{redactText((p.board ? `${p.board} · ` : "") + (p.title || p.reference))}</span>
      </a>
    </Tooltip>
  );
}
