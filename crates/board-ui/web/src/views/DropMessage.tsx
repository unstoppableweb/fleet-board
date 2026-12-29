import { createEffect, createSignal, onCleanup, Show, type JSX } from "solid-js";
import type { Position } from "../api/types";
import { boardMembershipGuidance } from "../features";
import { countEdits, registerDraft } from "../navGuard";
import { redactText } from "../safeLinks";
import { Button } from "../ui/Button";
import { keepFocusOnChange, wrapTab } from "../ui/layers";
import { Notice } from "../ui/Notice";
import "../styles/item-panel.css";

export interface PendingDrop {
  task: string;
  status: string;
  position: Position;
  label: string;
  to: string;
}

export function DropMessage(props: { drop: PendingDrop; hidden?: boolean; readOnly: boolean; join?: () => Promise<void>; confirm: (message: string) => void; cancel: () => void }): JSX.Element {
  const [message, setMessage] = createSignal("");
  const [joining, setJoining] = createSignal(false);
  onCleanup(registerDraft("a move message", () => message().trim() !== ""));
  let text: HTMLTextAreaElement | undefined;
  let form: HTMLFormElement | undefined;
  const task = props.drop.task;
  onCleanup(() => queueMicrotask(() => {
    if (document.activeElement === document.body) document.querySelector<HTMLElement>(`[data-task="${CSS.escape(task)}"]`)?.focus();
  }));
  const top = (): boolean => { const d = document.querySelectorAll('[aria-modal="true"]'); return d[d.length - 1] === form; };
  const submit = (): void => { if (!props.hidden && !props.readOnly && top()) props.confirm(message()); };
  createEffect(() => { if (!props.hidden && top()) text?.focus(); });
  keepFocusOnChange(() => props.readOnly, (element) => form?.contains(element) === true, () => props.hidden || !top() ? undefined : text);
  return (
    <div class="dialog-backdrop" hidden={props.hidden} inert={props.hidden}>
      <form ref={(el) => countEdits((form = el))} class="dialog" role="dialog" aria-modal={props.hidden ? undefined : "true"} aria-labelledby="drop-message-title" data-testid="drop-message" onSubmit={(e) => { e.preventDefault(); submit(); }} onKeyDown={(e) => {
        if (props.hidden || !top()) return;
        if (e.key === "Escape") { e.preventDefault(); props.cancel(); }
        else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); submit(); }
        else if (e.key === "Tab" && form) wrapTab(e, form);
      }}>
        <h2 id="drop-message-title">{redactText(`Move ${props.drop.label} to ${props.drop.to}`)}</h2>
        <Show when={props.readOnly}>
          <Notice actions={props.join ? (
            <Button variant="primary" size="sm" busy={joining()} onClick={() => {
              setJoining(true);
              void props.join?.().finally(() => setJoining(false));
            }}>{joining() ? "Joining…" : "Join board"}</Button>
          ) : undefined}>
            {boardMembershipGuidance("Join this board to move this item.", props.join !== undefined)}
          </Notice>
        </Show>
        <textarea ref={text} class="editor" data-testid="drop-message-text" aria-label="Message (optional, markdown)"
          rows={4} maxLength={4096} placeholder="Why it moved (optional)" value={message()} onInput={(e) => setMessage(e.currentTarget.value)} />
        <div class="editor-actions">
          <span class="muted">Kept in the item's history and sent to its subscribers.</span>
          <span class="spacer" />
          <button type="button" class="tool" data-testid="drop-message-cancel" onClick={() => props.cancel()}>Cancel</button>
          <Button type="submit" size="sm" variant={props.readOnly ? "secondary" : "primary"} disabled={props.readOnly} testid="drop-message-move">Move</Button>
        </div>
      </form>
    </div>
  );
}
