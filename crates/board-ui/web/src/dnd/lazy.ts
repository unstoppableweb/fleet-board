import { CARD_CONTROL } from "./targets";
import type { DndOptions } from "./dnd";

/** Start loading on mount, while click and Enter keep working. */
export function attachLazyDnd(options: DndOptions): () => void {
  const { root } = options;
  const listeners = new AbortController();
  const capture = { capture: true, signal: listeners.signal };
  let detach: (() => void) | undefined;
  let press: PointerEvent | undefined;
  let crossed = false;

  // A grab started before the engine attached cannot lift. Suppress the
  // trailing click if that pointer moved, including within the source card.
  const onDown = (event: PointerEvent): void => {
    if (!event.isPrimary) return;
    crossed = false;
    press = !detach && event.button === 0 && event.target instanceof Element &&
      !event.target.closest(CARD_CONTROL) && event.target.closest("article.card[data-task]") ? event : undefined;
  };
  const onMove = (event: PointerEvent): void => {
    if (press?.pointerId === event.pointerId &&
        Math.hypot(event.clientX - press.clientX, event.clientY - press.clientY) > 4) crossed = true;
  };
  const onCancel = (event: PointerEvent): void => {
    if (press?.pointerId === event.pointerId) press = undefined;
  };
  const onClick = (event: MouseEvent): void => {
    if (!press || !event.detail || (event instanceof PointerEvent && event.pointerId !== press.pointerId)) return;
    if (crossed) {
      event.preventDefault();
      event.stopPropagation();
    }
    press = undefined;
  };
  root.addEventListener("pointerdown", onDown, capture);
  root.addEventListener("click", onClick, capture);
  window.addEventListener("pointermove", onMove, capture);
  window.addEventListener("pointercancel", onCancel, capture);
  void import("./dnd").then(({ attachDnd }) => {
    if (listeners.signal.aborted) return;
    detach = attachDnd(options);
    root.dataset.dndReady = "true";
  }, () => {
    // Drag stays unavailable if this build's chunk cannot load.
  });
  return () => {
    listeners.abort();
    delete root.dataset.dndReady;
    detach?.();
  };
}
