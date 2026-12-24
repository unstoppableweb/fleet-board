import { onCleanup, Show, type JSX } from "solid-js";
import { Popover } from "../ui/Popover";
import { StatusGlyph } from "../ui/StatusGlyph";
import { dismissPending } from "./itemActions";

export default function TaskReferencePreview(p: {
  anchor: HTMLElement;
  reference: string;
  title: string;
  category?: string;
  status?: string;
  close: () => void;
  enter: () => void;
  leave: () => void;
}): JSX.Element {
  // Escape can arrive from outside the preview while focus stays on the task.
  onCleanup(dismissPending(undefined, p.close, (node) => p.anchor.contains(node)));
  return (
    <Popover open anchor={() => p.anchor} onClose={p.close}>
      <div aria-hidden="true" data-testid="task-reference-preview"
        onPointerEnter={() => p.enter()} onPointerLeave={() => p.leave()}>
        <div class="column-row"><span class="field-content item-ref">{p.reference}</span></div>
        <div class="column-row"><span class="field-content">{p.title}</span></div>
        <Show when={p.status}>
          {(status) => <div class="column-row"><StatusGlyph category={p.category ?? "unknown"} />{status()}</div>}
        </Show>
      </div>
    </Popover>
  );
}
