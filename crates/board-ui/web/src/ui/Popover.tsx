// Popover: the one overlay layer every menu, picker and small panel sits on
// (docs/design/overlays.md). It owns the portal, placement beside a trigger,
// a point or a row (`place.ts`: flipped and clamped into the viewport),
// dismissal (Esc, an outside press, Tab out of a menu), the layer
// (`--z-index-dropdown`) and the surface. The caller owns the open state,
// the trigger and the contents, and gets told why it should close.
//
// Nested layers (a submenu, a select opened inside a popover) know their
// parent: a press inside a child counts as inside its parents, and Esc
// closes the innermost layer only. A layer tells its contents its id
// (`LayerContext`), so any popover opened inside one (a Select or Combobox
// in a small form) is its child without the caller wiring it.
import { createContext, createEffect, createSignal, onCleanup, Show, useContext, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import { uid } from "./ids";
import { LayerContext, parents, within } from "./layers";
import { place, type Placement, type Rect } from "./place";
import "./popover.css";

export type CloseReason = "escape" | "outside" | "tab" | "select" | "back";

export interface PopoverProps {
  open: boolean;
  /** What it sits beside: the trigger element, or a rectangle (a point, a row). */
  anchor: () => Element | Rect | undefined;
  placement?: Placement;
  onClose: (reason: CloseReason) => void;
  /** The layer this one opened from (a submenu's menu), so presses inside it are inside. Default: the layer it renders inside. */
  parent?: string;
  /** Its id, for children to name as their parent. */
  layer?: string;
  /** `dialog` for a small panel (named by `label`); a menu's own list brings its role. */
  role?: "dialog";
  label?: string;
  /** Keep Tab inside (a small form; the default for a `dialog`); a menu instead closes on Tab. */
  trapFocus?: boolean;
  /** A `dialog` panel: where focus goes on close when the control that opened it has left the document (a menu row). */
  returnFocus?: () => HTMLElement | undefined;
  /** False while an action it started runs: an outside press and Esc then do nothing. */
  dismissable?: () => boolean;
  /**
   * A combobox's list under its field: at least the field's width (within the viewport), and
   * kept below it, shorter and scrolling, while 120 px fit there, so it never covers the
   * field's own heading. With less room it flips as any overlay does.
   */
  matchAnchor?: boolean;
  class?: string;
  testid?: string;
  children: JSX.Element;
}


const toRect = (anchor: Element | Rect): Rect => {
  if (!(anchor instanceof Element)) return anchor;
  const r = anchor.getBoundingClientRect();
  return { top: r.top, left: r.left, width: r.width, height: r.height };
};

/** What can take the focus in a dialog or a popover. */
export const FOCUSABLE = "a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])";

/** Keeps Tab and Shift+Tab inside `dialog`: past the last element to the first, and back. */
export function wrapTab(e: KeyboardEvent, dialog: HTMLElement, selector = FOCUSABLE): void {
  const focusable = [...dialog.querySelectorAll<HTMLElement>(selector)];
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (first === undefined || last === undefined) return;
  if (e.shiftKey && document.activeElement === first) {
    e.preventDefault();
    last.focus();
  } else if (!e.shiftKey && document.activeElement === last) {
    e.preventDefault();
    first.focus();
  }
}

/** Dismiss portaled popovers when the dialog that owns them is hidden. */
export const HiddenDialog = createContext<() => boolean>();

export function Popover(props: PopoverProps): JSX.Element {
  const hidden = useContext(HiddenDialog);
  if (hidden !== undefined) {
    createEffect(() => {
      if (hidden() && props.open) props.onClose("outside");
    });
  }
  return (
    <Show when={props.open && !hidden?.()}>
      <Layer {...props} />
    </Show>
  );
}

function Layer(props: PopoverProps): JSX.Element {
  const id = props.layer ?? uid("layer");
  const inside = useContext(LayerContext);
  let el: HTMLDivElement | undefined;
  const [pos, setPos] = createSignal<{ top: number; left: number; side: string } | null>(null);
  parents.set(id, props.parent ?? inside);
  onCleanup(() => parents.delete(id));

  const update = (): void => {
    const anchor = props.anchor();
    if (el === undefined || anchor === undefined) return;
    // A run-time size, measured like the position (docs/design/lint.md): never a design value.
    if (props.matchAnchor === true && anchor instanceof Element) {
      const field = anchor.getBoundingClientRect();
      const below = window.innerHeight - field.bottom - 12;
      el.style.minWidth = `${Math.min(field.width, window.innerWidth - 16)}px`;
      el.style.maxWidth = "calc(100vw - 16px)";
      el.style.maxHeight = below >= 120 ? `${Math.min(below, 420)}px` : "";
    }
    const box = el.getBoundingClientRect();
    const placed = place(toRect(anchor), { width: box.width, height: box.height }, { width: window.innerWidth, height: window.innerHeight }, props.placement);
    setPos(placed);
  };
  let frame = 0;
  const schedule = (): void => {
    cancelAnimationFrame(frame);
    frame = requestAnimationFrame(update);
  };
  createEffect(() => {
    // Placed once it has a size, then kept in place as the page scrolls or resizes.
    queueMicrotask(update);
    window.addEventListener("resize", schedule);
    window.addEventListener("scroll", schedule, true);
    const observer = typeof ResizeObserver === "undefined" ? undefined : new ResizeObserver(schedule);
    if (el !== undefined) observer?.observe(el);
    onCleanup(() => {
      cancelAnimationFrame(frame);
      window.removeEventListener("resize", schedule);
      window.removeEventListener("scroll", schedule, true);
      observer?.disconnect();
    });
  });

  // A small panel (`dialog`) owns its focus: opening moves focus to its first control, and
  // closing hands it back to the control that opened it (docs/design/overlays.md). A menu or
  // a combobox list keeps its own focus model (MenuList), so only a panel does this.
  if (props.role === "dialog") {
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
    queueMicrotask(() => {
      if (el === undefined || !el.isConnected) return;
      const target = el.querySelector<HTMLElement>(FOCUSABLE) ?? el;
      target.focus({ preventScroll: true });
    });
    onCleanup(() => {
      // Only when focus is still in the panel (or was dropped with it): a press that moved
      // focus elsewhere keeps it there.
      const active = document.activeElement;
      const lost = active === null || active === document.body || (el?.contains(active) ?? false);
      // The opener, or the caller's fallback when it has left the document (a menu row
      // that opened this panel and closed with its menu).
      const back = opener?.isConnected === true ? opener : props.returnFocus?.();
      if (lost) back?.focus({ preventScroll: true });
    });
  }

  const dismissable = (): boolean => props.dismissable?.() ?? true;
  const onPointerDown = (e: PointerEvent): void => {
    const target = e.target;
    if (!(target instanceof Node)) return;
    // Inside this layer or a layer opened from it.
    const layerEl = target instanceof Element ? target.closest("[data-ui-layer]") : target.parentElement?.closest("[data-ui-layer]");
    if (layerEl instanceof HTMLElement && within(layerEl.dataset.uiLayer, id)) return;
    // The trigger toggles itself.
    const anchor = props.anchor();
    if (anchor instanceof Element && anchor.contains(target)) return;
    if (dismissable()) props.onClose("outside");
  };
  document.addEventListener("pointerdown", onPointerDown, true);
  onCleanup(() => document.removeEventListener("pointerdown", onPointerDown, true));

  const onKeyDown = (e: KeyboardEvent): void => {
    if (e.defaultPrevented) return;
    if (e.key === "Escape") {
      // The innermost layer only: never a panel or dialog behind it.
      e.preventDefault();
      e.stopPropagation();
      if (dismissable()) props.onClose("escape");
      return;
    }
    // A dialog panel is portaled to the end of the page, so Tab out of it would land in the
    // browser's own UI while it stays open: it keeps Tab inside unless told otherwise.
    if (e.key === "Tab" && (props.trapFocus ?? props.role === "dialog") && el !== undefined) {
      // Tab stops only: a roving item (tabindex -1, as in a grid) is not one.
      const focusable = [...el.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((n) => n.tabIndex >= 0);
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      // Nothing to focus yet (a lazy panel still loading): Tab stays on the panel.
      if (first === undefined || last === undefined) {
        e.preventDefault();
        return;
      }
      if (e.shiftKey && (document.activeElement === first || document.activeElement === el)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    }
  };

  return (
    <Portal>
      <div
        ref={el}
        class={props.class ? `ui-popover ${props.class}` : "ui-popover"}
        data-ui-layer={id}
        data-placed={pos() === null ? undefined : pos()?.side}
        data-testid={props.testid}
        role={props.role}
        tabindex={props.role === "dialog" ? -1 : undefined}
        aria-label={props.role === "dialog" ? props.label : undefined}
        aria-modal={props.role === "dialog" ? "false" : undefined}
        // A run-time position (docs/design/lint.md allows it): placement is computed, never a design value.
        style={{ top: `${pos()?.top ?? 0}px`, left: `${pos()?.left ?? 0}px` }}
        onKeyDown={onKeyDown}
      >
        <LayerContext.Provider value={id}>{props.children}</LayerContext.Provider>
      </div>
    </Portal>
  );
}
