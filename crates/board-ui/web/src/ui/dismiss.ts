// Closing a header menu (the Settings, Waiting on you, Find PR and sign-in
// menus): they sit on the dropdown layer, above modals (overlays.md), so one
// must never stay open once something else takes over.
import { onCleanup } from "solid-js";

/**
 * While a menu is open, close it on a pointer press outside `root`, or when
 * focus moves to an element outside it (a dialog opened over it takes focus,
 * from a shortcut or a click). Call it inside the effect that runs while the
 * menu is open; the listeners go when that effect re-runs or is disposed.
 */
export function dismissOutside(root: HTMLElement | undefined, close: () => void): void {
  const outside = (e: Event): void => {
    if (root && e.target instanceof Node && !root.contains(e.target)) close();
  };
  document.addEventListener("pointerdown", outside, true);
  document.addEventListener("focusin", outside, true);
  onCleanup(() => {
    document.removeEventListener("pointerdown", outside, true);
    document.removeEventListener("focusin", outside, true);
  });
}
