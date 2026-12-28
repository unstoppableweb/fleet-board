import { CARD_CONTROL, isTouch, MOUSE_SLOP, TOUCH_HOLD_MS, TOUCH_SLOP } from "./targets";
import type { DndOptions } from "./dnd";

/** Loads the drag engine on the first drag intent while click and Enter keep working. */
export function attachLazyDnd(options: DndOptions): () => void {
  const { root } = options;
  const listeners = new AbortController();
  const { signal } = listeners;
  const capture = { capture: true, signal };
  let detach: (() => void) | undefined;
  let loading = false, suppressClick = false, crossed = false, timer = 0;
  let press: PointerEvent | undefined, last: PointerEvent | undefined;
  let keys: KeyboardEvent[] | undefined;

  const clear = (): void => { clearTimeout(timer); press = last = undefined; crossed = false; };
  const load = (): void => {
    if (loading || detach) return;
    loading = true;
    void import("./dnd").then(({ attachDnd }) => {
      if (signal.aborted) return;
      detach = attachDnd(options, crossed ? { press, last } : keys ? { keys } : undefined);
      clear();
      keys = undefined;
      if (!suppressClick) listeners.abort();
    }, () => { loading = false; clear(); keys = undefined; });
  };
  const onDown = (e: PointerEvent): void => {
    if (detach || !e.isPrimary) return;
    clear();
    keys = undefined;
    const card = e.button === 0 && e.target instanceof Element && !e.target.closest(CARD_CONTROL)
      ? e.target.closest<HTMLElement>("article.card[data-task]") : null;
    if (!card?.dataset.task || !options.canDrag(card.dataset.task)) return;
    press = last = e;
    if (isTouch(e)) timer = window.setTimeout(() => { if (press === e && last?.type !== "pointerup") { crossed = true; load(); } }, TOUCH_HOLD_MS);
  };
  const onMove = (e: PointerEvent): void => {
    if (!press || last?.type === "pointerup" || e.pointerId !== press.pointerId) return;
    last = e;
    const d = Math.hypot(e.clientX - press.clientX, e.clientY - press.clientY);
    if (isTouch(press)) { if (!crossed && d > TOUCH_SLOP) clear(); }
    else if (!crossed && d > MOUSE_SLOP) { crossed = true; load(); }
  };
  const onEnd = (e: PointerEvent): void => {
    if (!press || last?.type === "pointerup" || e.pointerId !== press.pointerId) return;
    if (e.type === "pointercancel") { clear(); return; }
    clearTimeout(timer);
    if (isTouch(press) && e.timeStamp - press.timeStamp >= TOUCH_HOLD_MS) crossed = true;
    if (!crossed) { clear(); return; }
    last = e;
    suppressClick = true;
    setTimeout(() => { suppressClick = false; if (detach) listeners.abort(); }, 0);
  };
  const onTouchMove = (e: TouchEvent): void => { if (press && isTouch(press) && crossed && last?.type !== "pointerup") e.preventDefault(); };
  const onClick = (e: MouseEvent): void => {
    if (!suppressClick || !e.detail) return;
    e.preventDefault();
    e.stopPropagation();
    suppressClick = false;
    if (detach) listeners.abort();
  };
  const onKeyDown = (e: KeyboardEvent): void => {
    if (detach) return;
    if (crossed && e.key === "Escape") { clear(); return; }
    if (keys) {
      if (!/^(Arrow(Up|Down|Left|Right)| |Enter|Escape|Tab)$/.test(e.key)) return;
      e.preventDefault();
      e.stopPropagation();
      if (e.key === "Escape" || e.key === "Tab") keys = undefined;
      else keys.push(e);
      return;
    }
    if ((e.key === " " || e.key === "Spacebar") && e.shiftKey && e.target instanceof HTMLElement &&
        e.target.dataset.task && root.contains(e.target) && options.canDrag(e.target.dataset.task)) {
      e.preventDefault();
      e.stopPropagation();
      keys = [e];
      load();
    }
  };

  root.dataset.dndReady = "true";
  root.addEventListener("pointerdown", onDown, capture);
  root.addEventListener("click", onClick, capture);
  window.addEventListener("pointermove", onMove, capture);
  window.addEventListener("pointerup", onEnd, capture);
  window.addEventListener("pointercancel", onEnd, capture);
  window.addEventListener("touchmove", onTouchMove, { passive: false, signal });
  document.addEventListener("keydown", onKeyDown, capture);
  return () => { clear(); keys = undefined; listeners.abort(); detach?.(); delete root.dataset.dndReady; };
}
