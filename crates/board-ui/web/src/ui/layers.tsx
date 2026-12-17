// The overlay layers' registry (docs/design/overlays.md): every open layer (a Popover, a
// ConfirmDialog, a Tooltip) and the layer it opened from, so a press inside a child counts
// as inside its parents. Its own module, with no Popover code, so a primitive that only
// registers (Tooltip, imported by Button on the first load) doesn't pull Popover in.
import { createContext, onCleanup, useContext, type JSX } from "solid-js";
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

export function dialogKeys(event: KeyboardEvent & { currentTarget: HTMLElement }, props: { busy?: boolean; onCancel: () => void }): void {
  if (event.key === "Escape") {
    event.preventDefault();
    event.stopPropagation();
    if (!props.busy) props.onCancel();
  } else if (event.key === "Tab") {
    const buttons = event.currentTarget.querySelectorAll<HTMLButtonElement>("button:not([disabled])");
    const first = buttons[0];
    const last = buttons[buttons.length - 1];
    if (document.activeElement === (event.shiftKey ? first : last)) {
      event.preventDefault();
      (event.shiftKey ? last : first)?.focus();
    }
  }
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
