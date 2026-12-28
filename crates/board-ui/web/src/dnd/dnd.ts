// Pointer and keyboard drag-and-drop for windowed columns (ARCHITECTURE §8.2).
// Framework-agnostic: it reads the DOM through data attributes
//   [data-status] a column, containing [data-scroll] (its scroll box) and
//   [data-space] (the positioned list); [data-task] a card.
// Rows have a fixed height, so a drop slot is arithmetic on the scroll
// offset and works for cards outside the rendered window too.

import { CARD_CONTROL, isTouch, MOUSE_SLOP, TOUCH_HOLD_MS, TOUCH_SLOP } from "./targets";

export interface PendingDnd {
  press?: PointerEvent;
  last?: PointerEvent;
  keys?: readonly KeyboardEvent[];
}

export interface DndOptions {
  root: HTMLElement;
  /** Height of one card row in px (card + gap). */
  row: number | (() => number);
  /** Loaded ids of a column, in order. */
  ids(status: string): readonly string[];
  /** Columns in display order. */
  statuses(): readonly string[];
  canDrag(task: string): boolean;
  /** `index` is the position in the target column without the dragged card. */
  drop(task: string, status: string, index: number): void;
  label(task: string): string;
  statusName(status: string): string;
  announce(text: string): void;
  /**
   * The dragged task while a drag is active, then null. Views keep that
   * card rendered (pinned in their window) until the drag ends.
   */
  dragging?(task: string | null): void;
}

interface Target {
  status: string;
  /** Index in the column without the dragged card. */
  index: number;
}

interface Drag {
  task: string;
  from: Target;
  target: Target | null;
  card: HTMLElement;
  ghost: HTMLElement | null;
  dx: number;
  dy: number;
  x: number;
  y: number;
  keyboard: boolean;
}

interface Pending {
  task: string;
  card: HTMLElement;
  pointerId: number;
  x: number;
  y: number;
  touch: boolean;
  timer: ReturnType<typeof setTimeout> | null;
}

const EDGE = 48;

export function attachDnd(opts: DndOptions, initial?: PendingDnd): () => void {
  const { root } = opts;
  const row = (): number => (typeof opts.row === "function" ? opts.row() : opts.row);
  let pending: Pending | null = null;
  let drag: Drag | null = null;
  let line: HTMLElement | null = null;
  let frame = 0;

  const column = (status: string): HTMLElement | null =>
    root.querySelector<HTMLElement>(`[data-status="${CSS.escape(status)}"]`);
  const without = (status: string, task: string): string[] => opts.ids(status).filter((id) => id !== task);
  const origin = (task: string, card: HTMLElement): Target | null => {
    const status = card.closest<HTMLElement>("[data-status]")?.dataset.status;
    if (!status) return null;
    const index = opts.ids(status).indexOf(task);
    return index < 0 ? null : { status, index };
  };
  const describe = (t: Target, task: string): string =>
    `${opts.statusName(t.status)}, position ${t.index + 1} of ${without(t.status, task).length + 1}`;

  function showLine(target: Target | null): void {
    if (!drag || !target) {
      line?.remove();
      return;
    }
    const col = column(target.status);
    const space = col?.querySelector<HTMLElement>("[data-space]");
    if (!space) return;
    // Slot in the rendered list, which still contains the dragged card.
    const same = target.status === drag.from.status;
    const slot = same && target.index >= drag.from.index ? target.index + 1 : target.index;
    if (!line) {
      line = document.createElement("div");
      line.className = "drop-line";
      line.setAttribute("aria-hidden", "true");
    }
    if (line.parentElement !== space) space.append(line);
    const r = row();
    line.style.transform = `translateY(${slot * r}px)`;
    if (drag.keyboard) {
      const scroll = col?.querySelector<HTMLElement>("[data-scroll]");
      if (scroll) {
        const top = slot * r;
        if (top < scroll.scrollTop) scroll.scrollTop = top - r;
        else if (top > scroll.scrollTop + scroll.clientHeight - r) scroll.scrollTop = top - scroll.clientHeight + r;
      }
      col?.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
  }

  function targetAt(x: number, y: number): Target | null {
    if (!drag) return null;
    let best: { status: string; distance: number; el: HTMLElement } | null = null;
    for (const el of root.querySelectorAll<HTMLElement>("[data-status]")) {
      const rect = el.getBoundingClientRect();
      const distance = x < rect.left ? rect.left - x : x > rect.right ? x - rect.right : 0;
      const status = el.dataset.status;
      if (status && (!best || distance < best.distance)) best = { status, distance, el };
    }
    const r = row();
    if (!best || best.distance > r * 2) return null;
    const scroll = best.el.querySelector<HTMLElement>("[data-scroll]");
    if (!scroll) return null;
    const rect = scroll.getBoundingClientRect();
    const offset = y - rect.top + scroll.scrollTop;
    const ids = opts.ids(best.status);
    let slot = Math.max(0, Math.min(ids.length, Math.round(offset / r)));
    if (best.status === drag.from.status && slot > drag.from.index) slot -= 1;
    return { status: best.status, index: slot };
  }

  function lift(task: string, card: HTMLElement, keyboard: boolean, x = 0, y = 0): Drag | null {
    const from = origin(task, card);
    if (!from || !opts.canDrag(task)) return null;
    const rect = card.getBoundingClientRect();
    drag = { task, from, target: from, card, ghost: null, dx: x - rect.left, dy: y - rect.top, x, y, keyboard };
    card.classList.add("lifted");
    root.classList.add("is-dragging");
    opts.dragging?.(task);
    // Keys go to the document while a keyboard drag is active: the focused
    // card may be re-rendered or scrolled away, and the drag must stay
    // controllable (Space, Enter, Escape, Tab, arrows) whatever has focus.
    if (keyboard) document.addEventListener("keydown", onDragKey, true);
    if (!keyboard) {
      const ghost = card.cloneNode(true) as HTMLElement;
      ghost.removeAttribute("data-task");
      ghost.removeAttribute("tabindex");
      ghost.removeAttribute("id");
      ghost.classList.add("ghost");
      ghost.setAttribute("aria-hidden", "true");
      ghost.style.width = `${rect.width}px`;
      ghost.style.transform = `translate(${rect.left}px, ${rect.top}px)`;
      document.body.append(ghost);
      drag.ghost = ghost;
      frame = requestAnimationFrame(autoScroll);
    }
    showLine(from);
    opts.announce(`Lifted ${opts.label(task)}. ${describe(from, task)}. Arrow keys move, Space or Enter drops, Escape cancels.`);
    return drag;
  }

  function finish(commit: boolean): void {
    const d = drag;
    drag = null;
    document.removeEventListener("keydown", onDragKey, true);
    if (d) opts.dragging?.(null);
    cancelAnimationFrame(frame);
    line?.remove();
    root.classList.remove("is-dragging");
    if (!d) return;
    d.card.classList.remove("lifted");
    root.querySelector<HTMLElement>(`[data-task="${CSS.escape(d.task)}"]`)?.classList.remove("lifted");
    d.ghost?.remove();
    const t = d.target;
    const moved = t && (t.status !== d.from.status || t.index !== d.from.index);
    if (commit && t && moved) {
      opts.drop(d.task, t.status, t.index);
      opts.announce(`Dropped ${opts.label(d.task)} in ${describe(t, d.task)}.`);
    } else {
      opts.announce(`${opts.label(d.task)} not moved.`);
    }
    if (d.keyboard) refocus(d.task, t?.status ?? d.from.status);
  }

  /** Puts the focus back on the card; a card that is not shown (held below the loaded range) leaves it on the column that received it. */
  function refocus(task: string, status: string): void {
    requestAnimationFrame(() => {
      if (document.activeElement?.closest('[aria-modal="true"]')) return;
      const card = root.querySelector<HTMLElement>(`[data-task="${CSS.escape(task)}"]`);
      if (card) {
        card.focus();
        return;
      }
      const target = column(status);
      if (!target) return;
      if (!target.hasAttribute("tabindex")) target.tabIndex = -1;
      target.focus();
    });
  }

  function autoScroll(): void {
    if (!drag || drag.keyboard) return;
    const { x, y } = drag;
    const t = drag.target;
    const scroll = t ? column(t.status)?.querySelector<HTMLElement>("[data-scroll]") : null;
    let changed = false;
    if (scroll) {
      const rect = scroll.getBoundingClientRect();
      if (y < rect.top + EDGE && scroll.scrollTop > 0) {
        scroll.scrollTop -= Math.ceil((rect.top + EDGE - y) / 4);
        changed = true;
      } else if (y > rect.bottom - EDGE) {
        const before = scroll.scrollTop;
        scroll.scrollTop += Math.ceil((y - rect.bottom + EDGE) / 4);
        changed = scroll.scrollTop !== before;
      }
    }
    const board = root.getBoundingClientRect();
    const left = root.scrollLeft;
    if (x < board.left + EDGE) root.scrollLeft -= 12;
    else if (x > board.right - EDGE) root.scrollLeft += 12;
    // Columns moved under a still pointer: the drop target is wherever it is now.
    if (changed || root.scrollLeft !== left) retarget();
    frame = requestAnimationFrame(autoScroll);
  }

  /** Re-runs the hit test at the pointer's last position. */
  function retarget(): void {
    if (!drag || drag.keyboard) return;
    drag.target = targetAt(drag.x, drag.y);
    showLine(drag.target);
  }

  // Any scroll during a pointer drag (auto-scroll, wheel, a scrollbar, a
  // column re-rendering) moves content under the pointer. Scroll events do
  // not bubble, so listen in the capture phase.
  function onScroll(): void {
    retarget();
  }

  // ---- Pointer -------------------------------------------------------------

  function onPointerDown(e: PointerEvent): void {
    if (drag || e.button !== 0 || !(e.target instanceof Element)) return;
    if (e.target.closest(CARD_CONTROL)) return;
    const card = e.target.closest<HTMLElement>("[data-task]");
    const task = card?.dataset.task;
    if (!card || !task || !root.contains(card)) return;
    const touch = isTouch(e);
    pending = { task, card, pointerId: e.pointerId, x: e.clientX, y: e.clientY, touch, timer: null };
    if (touch) {
      // Touch drags start with a short hold so a swipe still scrolls the column.
      pending.timer = setTimeout(() => {
        const p = pending;
        if (!p) return;
        pending = null;
        lift(p.task, p.card, false, p.x, p.y);
      }, TOUCH_HOLD_MS);
    }
  }

  function onPointerMove(e: PointerEvent): void {
    if (pending && e.pointerId === pending.pointerId) {
      const distance = Math.hypot(e.clientX - pending.x, e.clientY - pending.y);
      if (pending.touch) {
        if (distance > TOUCH_SLOP) clearPending();
      } else if (distance > MOUSE_SLOP) {
        const p = pending;
        clearPending();
        lift(p.task, p.card, false, p.x, p.y);
      }
    }
    if (!drag || drag.keyboard) return;
    e.preventDefault();
    drag.x = e.clientX;
    drag.y = e.clientY;
    if (drag.ghost) drag.ghost.style.transform = `translate(${e.clientX - drag.dx}px, ${e.clientY - drag.dy}px)`;
    drag.target = targetAt(e.clientX, e.clientY);
    showLine(drag.target);
  }

  function onPointerUp(e: PointerEvent): void {
    if (pending && e.pointerId === pending.pointerId) clearPending();
    if (drag && !drag.keyboard) {
      if (e.type === "pointerup") {
        // Drop where the pointer is now, whatever scrolled since the last move.
        drag.x = e.clientX;
        drag.y = e.clientY;
        retarget();
      }
      finish(e.type === "pointerup");
    }
  }

  function clearPending(): void {
    if (pending?.timer) clearTimeout(pending.timer);
    pending = null;
  }

  function onTouchMove(e: TouchEvent): void {
    // Keep the browser from scrolling (and cancelling the pointer) mid-drag.
    if (drag && !drag.keyboard) e.preventDefault();
  }

  // ---- Keyboard ------------------------------------------------------------


  function onKeyDown(e: KeyboardEvent): void {
    if (drag && !drag.keyboard) {
      if (e.key === "Escape") {
        e.preventDefault();
        finish(false);
      }
      return;
    }
    if (!drag) {
      // Shift+Space picks a card up (`card.move.pick-up` in the shortcut registry, listed for the
      // `?` sheet; the drag owns its keys): a plain Space is the peek (Linear's key).
      if ((e.key === " " || e.key === "Spacebar") && e.shiftKey && e.target instanceof HTMLElement) {
        const task = e.target.dataset.task;
        if (task && root.contains(e.target)) {
          e.preventDefault();
          lift(task, e.target, true);
        }
      }
    }
    // An active keyboard drag is handled by `onDragKey` on the document.
  }

  function applyDragKey(key: string): boolean {
    if (!drag?.keyboard) return false;
    const t = drag.target ?? drag.from;
    const order = opts.statuses();
    const size = (status: string): number => without(status, drag?.task ?? "").length;
    let next: Target | null = null;
    switch (key) {
      case "ArrowUp":
        next = { status: t.status, index: Math.max(0, t.index - 1) };
        break;
      case "ArrowDown":
        next = { status: t.status, index: Math.min(size(t.status), t.index + 1) };
        break;
      case "ArrowLeft":
      case "ArrowRight": {
        const at = order.indexOf(t.status) + (key === "ArrowLeft" ? -1 : 1);
        const status = order[at];
        if (status) next = { status, index: Math.min(size(status), t.index) };
        break;
      }
      case " ":
      case "Enter":
        finish(true);
        return true;
      case "Escape":
      case "Tab":
        finish(false);
        return true;
      default:
        return false;
    }
    if (next) {
      drag.target = next;
      showLine(next);
      opts.announce(describe(next, drag.task));
    }
    return true;
  }

  function onDragKey(e: KeyboardEvent): void {
    if (!drag?.keyboard) return;
    // The drag owns the keyboard until it ends.
    e.stopPropagation();
    if (applyDragKey(e.key)) e.preventDefault();
  }

  const listeners = new AbortController();
  const { signal } = listeners;
  const nonPassive = { signal, passive: false };
  root.addEventListener("pointerdown", onPointerDown, { signal });
  window.addEventListener("pointermove", onPointerMove, nonPassive);
  window.addEventListener("pointerup", onPointerUp, { signal });
  window.addEventListener("pointercancel", onPointerUp, { signal });
  window.addEventListener("touchmove", onTouchMove, nonPassive);
  root.addEventListener("keydown", onKeyDown, { signal });
  root.addEventListener("scroll", onScroll, { signal, capture: true, passive: true });
  root.dataset.dndReady = "true";
  if (initial?.press) {
    const card = initial.press.target instanceof Element ? initial.press.target.closest<HTMLElement>("article.card[data-task]") : null;
    const last = initial.last ?? initial.press;
    const drop = last.type === "pointerup";
    if (card?.isConnected && card.dataset.task && (!drop || last.timeStamp <= 0 || performance.now() - last.timeStamp < 1000)) {
      const active = lift(card.dataset.task, card, false, initial.press.clientX, initial.press.clientY);
      if (active) {
        active.x = last.clientX;
        active.y = last.clientY;
        if (active.ghost) active.ghost.style.transform = `translate(${last.clientX - active.dx}px, ${last.clientY - active.dy}px)`;
        active.target = targetAt(last.clientX, last.clientY);
        if (drop) finish(true);
        else showLine(active.target);
      }
    }
  } else if (initial?.keys?.length) {
    const [first, ...rest] = initial.keys;
    const card = first?.target instanceof HTMLElement ? first.target : null;
    if (card?.isConnected && document.activeElement === card && card.dataset.task && lift(card.dataset.task, card, true)) {
      for (const key of rest) if (!applyDragKey(key.key)) break;
    }
  }
  return () => {
    delete root.dataset.dndReady;
    listeners.abort();
    finish(false);
    clearPending();
  };
}
