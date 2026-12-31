// "Discard unsaved changes?": the one confirmation for every
// registered draft (`navGuard.ts`), shown by App, in the lazy prompts chunk
// with the switch question. It names the dirty places, kept current while it
// is open. Keep editing is focused and is what Escape does: the drafts stay.
// Discard changes goes on: the leave's own continuation when it has one (a
// pasted link's decision, a refused Back redone), else to the address. Once
// nothing is left unsaved while it is open (a save in flight landed, settings
// access was lost, the editor closed), the leave goes ahead as on Discard
// rather than being dropped unseen. The markup and test
// ids are the settings page's confirmation's (`settingsKit.tsx`), where this
// question used to live. Like the switch question it is portalled onto the
// modal layer after any dialog already open (an attachment preview, the
// create form), and takes the keys first (a window capture listener runs
// before a dialog's document one).
import { createEffect, createMemo, createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import { enterModal, focusUnderlyingModal, isTopModal } from "./modalStack";
import { discardDrafts, navigateAnyway, onDraftsChanged, unsavedPlaces, type Leave } from "../navGuard";

export function UnsavedPrompt(props: {
  /** Where the viewer asked to go (the latest refused move while it is open). */
  leave: Leave;
  /** Closes the question (App's). */
  close: () => void;
}): JSX.Element {
  let box: HTMLDivElement | undefined;
  const opener = document.activeElement instanceof HTMLElement && document.activeElement !== document.body ? document.activeElement : null;
  let restoreFocus: (() => void) | undefined = () => {
    if (opener?.isConnected) opener.focus();
  };
  const [drafts, setDrafts] = createSignal(0);
  onCleanup(onDraftsChanged(() => setDrafts((n) => n + 1)));
  const places = createMemo((): string[] => {
    drafts();
    return unsavedPlaces();
  });
  /** Goes where the viewer asked: the leave's continuation when given, else the address. */
  const go = ({ to, proceed }: Leave): void => {
    if (proceed !== undefined) proceed();
    else navigateAnyway(to);
  };
  const close = (pending: Leave, keepEditing: boolean): void => {
    if (keepEditing) restoreFocus = pending.focusOnCancel ?? (() => (opener?.isConnected ? opener.focus() : focusUnderlyingModal(box)));
    else if (pending.focusOnCancel) restoreFocus = undefined;
    props.close();
  };
  const keepEditing = (): void => close(props.leave, true);
  const discard = (): void => {
    const pending = props.leave;
    close(pending, false);
    discardDrafts();
    go(pending);
  };
  // Nothing left unsaved: the leave goes, once this update has settled (a
  // save's new board also re-runs the view's address sync, which would put
  // the old address back over it).
  createEffect(() => {
    if (places().length > 0) return;
    const pending = props.leave;
    close(pending, false);
    window.dispatchEvent(new Event("board:leave-settled"));
    queueMicrotask(() => go(pending));
  });
  onMount(() => box?.querySelector<HTMLElement>("[data-testid=confirm-cancel]")?.focus());
  onCleanup(() => restoreFocus?.());
  // While it is open no key reaches what is under it: Escape keeps editing,
  // Tab keeps focus inside, and single-key shortcuts stop here (Enter and
  // Space still press the focused button).
  // Keys belong to the topmost question only (one may open over the other).
  const me = {};
  onCleanup(enterModal(me));
  const onKey = (e: KeyboardEvent): void => {
    if (!isTopModal(me)) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopImmediatePropagation();
      keepEditing();
    } else if (e.key === "Tab" && box) {
      e.preventDefault();
      e.stopImmediatePropagation();
      const buttons = [...box.querySelectorAll<HTMLElement>("button")];
      const at = buttons.indexOf(document.activeElement as HTMLElement);
      const step = e.shiftKey ? buttons.length - 1 : 1;
      buttons[at < 0 ? 0 : (at + step) % buttons.length]?.focus();
    } else if (e.key.length === 1 && !e.altKey && !e.ctrlKey && !e.metaKey) {
      e.stopImmediatePropagation();
    }
  };
  window.addEventListener("keydown", onKey, true);
  onCleanup(() => window.removeEventListener("keydown", onKey, true));
  return (
    <Portal>
      <div class="dialog-backdrop">
        <div ref={box} class="dialog modal-question" role="dialog" aria-modal="true" aria-labelledby="unsaved-title" data-testid="confirm">
          <h2 id="unsaved-title">Discard unsaved changes?</h2>
          <p data-testid="unsaved-sections">You have unsaved changes in {places().join(", ")}. Leaving discards them.</p>
          <div class="editor-actions">
            <span class="spacer" />
            <button type="button" class="tool" data-testid="confirm-cancel" onClick={keepEditing}>
              Keep editing
            </button>
            <button type="button" class="primary danger" data-testid="confirm-ok" onClick={discard}>
              Discard changes
            </button>
          </div>
        </div>
      </div>
    </Portal>
  );
}
