import { Show, type JSX } from "solid-js";
import type { StealAsk } from "../store/itemController";
import { redactText } from "../safeLinks";
import { ConfirmDialog } from "../ui/ConfirmDialog";

/**
 * "Reassign from @x?": taking an item from its owner (or releasing it) needs a
 * yes. The kit's ConfirmDialog: focus is trapped, Esc answers no without
 * closing the panel, and focus returns to the Owner field.
 */
export function StealConfirm(p: { ask: StealAsk & { to: string | null }; answer: (yes: boolean) => void; waiting: boolean }): JSX.Element {
  return (
    <ConfirmDialog
      open
      busy={p.waiting}
      busyAction="Refreshing…"
      // Agent-written names: shown with no sign-in token (#106).
      title={redactText(p.ask.release || p.ask.to === null ? `Remove @${p.ask.from.name} as the owner?` : `Reassign from @${p.ask.from.name} to ${p.ask.to}?`)}
      action={p.ask.release ? "Remove owner" : "Reassign"}
      onConfirm={() => p.answer(true)}
      onCancel={() => p.answer(false)}
      testid="steal-confirm"
      actionTestid="steal-confirm-yes"
      cancelTestid="steal-confirm-cancel"
      data={{ from: redactText(p.ask.from.name), release: p.ask.release ? "true" : "false", again: p.ask.again ? "true" : "false", ...(p.ask.version === undefined ? {} : { version: String(p.ask.version) }) }}
    >
      <Show when={p.ask.again}>
        <span data-testid="steal-confirm-again">The item changed while you were deciding. </span>
      </Show>
      {p.ask.release
        ? redactText(`@${p.ask.from.name} owns this item. Choosing No owner takes it from them and leaves it unowned.`)
        : redactText(`@${p.ask.from.name} owns this item. Reassigning takes it from them.`)}
    </ConfirmDialog>
  );
}
