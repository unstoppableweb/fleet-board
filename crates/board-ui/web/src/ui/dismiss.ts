import { createEffect, createSignal, onCleanup } from "solid-js";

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

export function navigationMenu(onOpen?: () => void) {
  const [open, setOpen] = createSignal(false);
  let root: HTMLElement;
  const close = (): void => { setOpen(false); };
  createEffect(() => {
    if (open()) dismissOutside(root, close);
  });
  return {
    open,
    close,
    ref(node: HTMLElement) { root = node; },
    toggle() {
      if (!open()) onOpen?.();
      setOpen(!open());
    },
    keydown(event: KeyboardEvent) {
      if (event.key !== "Escape" || !open() || event.defaultPrevented) return;
      event.preventDefault();
      event.stopPropagation();
      close();
      root.querySelector("button")?.focus();
    },
  };
}
