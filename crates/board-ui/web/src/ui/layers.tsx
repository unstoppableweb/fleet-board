// The overlay layers' registry (docs/design/overlays.md): every open layer (a Popover, a
// ConfirmDialog, a Tooltip) and the layer it opened from, so a press inside a child counts
// as inside its parents. Its own module, with no Popover code, so a primitive that only
// registers (Tooltip, imported by Button on the first load) doesn't pull Popover in.
import { createComputed, createContext, on, onCleanup, useContext, type JSX } from "solid-js";
import { uid } from "./ids";

/** The layer a component renders inside, if any: a popover opened there is its child. */
export const LayerContext = createContext<string | undefined>(undefined);

/** Tells portaled popovers when their host is hidden. */
export const HiddenDialog = createContext<() => boolean>();

/** Each open layer's parent, to tell a press inside a child from an outside press. */
export const parents = new Map<string, string | undefined>();

/**
 * Registers a layer that is not a Popover (a ConfirmDialog) as a child of the layer it
 * renders inside, so a press inside it counts as inside its parents. Put the id on its
 * elements as `data-ui-layer`, and give its contents `LayerProvider`.
 */
export function useLayer(): string {
  const id = uid("layer");
  parents.set(id, useContext(LayerContext));
  onCleanup(() => parents.delete(id));
  return id;
}

/** Tells a layer's contents its id: a popover opened inside it is its child. */
export function LayerProvider(props: { layer: string; children: JSX.Element }): JSX.Element {
  return <LayerContext.Provider value={props.layer}>{props.children}</LayerContext.Provider>;
}

/** Whether `layer` is `ancestor` or opened (directly or not) from it. */
export function within(layer: string | undefined, ancestor: string): boolean {
  for (let at = layer; at !== undefined; at = parents.get(at)) if (at === ancestor) return true;
  return false;
}

/** Whether an element is in a marked layer or one of its portaled children. */
export function layerContains(selector: string, element: Element): boolean {
  const layerOf = (node: Element | null): string | undefined =>
    node?.closest<HTMLElement>("[data-ui-layer]")?.dataset.uiLayer;
  const layer = layerOf(document.querySelector(selector));
  return layer !== undefined && within(layerOf(element), layer);
}

export const FIELDS = "a[href],button:enabled,input:enabled,select:enabled,textarea:enabled";
export const FOCUSABLE = `${FIELDS},[tabindex]:not([tabindex='-1'])`;

/** Recover the same control position after a live list update removes the focused row. */
export function keepListFocus(list: Element, before: number, after: number, fallback: HTMLElement | null): void {
  const controls = list.children[before]?.querySelectorAll(FOCUSABLE);
  const at = controls ? Array.from(controls).indexOf(document.activeElement!) : -1;
  queueMicrotask(() => {
    if (document.activeElement !== document.body) return;
    const row = list.children[after] ?? list.lastElementChild;
    const next = row?.querySelectorAll<HTMLElement>(FOCUSABLE)[Math.max(0, at)];
    if (next?.isConnected) next.focus({ preventScroll: true });
    if (document.activeElement === document.body) fallback?.focus({ preventScroll: true });
  });
}

/** Keep focus in the same view if a state change removes or disables its control. */
export function keepFocusOnChange(state: () => unknown, contains: (element: Element) => boolean, fallback: () => HTMLElement | undefined): void {
  createComputed(on(state, () => {
    const held = document.activeElement;
    if (!held || !contains(held)) return;
    queueMicrotask(() => {
      const active = document.activeElement;
      if (active === document.body || (active === held && held.matches(":disabled"))) fallback()?.focus({ preventScroll: true });
    });
  }, { defer: true }));
}

export const isComposing = (event: KeyboardEvent): boolean => event.isComposing || event.keyCode === 229;
export function wrapTab(event: KeyboardEvent, dialog: HTMLElement, selector = FOCUSABLE): void {
  const candidates = [...dialog.querySelectorAll<HTMLElement>(selector)];
  const visible = (node: HTMLElement) => node.tabIndex >= 0 && node.getClientRects().length > 0;
  const first = candidates.find(visible);
  const last = candidates.findLast(visible);
  const active = document.activeElement;
  if (!first || !last) event.preventDefault();
  else if (event.shiftKey ? active === first || active === dialog : active === last) {
    event.preventDefault();
    (event.shiftKey ? last : first).focus();
  }
}
