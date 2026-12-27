import { createEffect, on, type Accessor } from "solid-js";

export type ItemAction = "parent" | "prs" | "deps" | "relate" | "duplicate" | "fields" | "links" | "move";
export type ItemActionCommand = { id: ItemAction; trigger: HTMLElement };
export type ItemActionRequest = { current: Accessor<ItemActionCommand | undefined>; clear(): void };

export function onItemAction(action: ItemActionRequest, id: ItemAction, frozen: () => boolean, run: (trigger: HTMLElement) => void): void {
  createEffect(on(action.current, (request) => {
    if (request?.id !== id) return;
    action.clear();
    if (request.trigger.isConnected && !frozen()) run(request.trigger);
  }));
}

export function restoreItemFocus(trigger?: HTMLElement, fallback?: HTMLElement | null): void {
  const at = document.activeElement;
  if (at === document.body || at?.getAttribute("data-testid") === "item-panel") trigger?.focus();
  if (document.activeElement === document.body) fallback?.focus();
}

export function afterRowRemoval(add: () => HTMLElement | undefined): () => void {
  const panel = add()?.closest<HTMLElement>(".item-panel") ?? document.activeElement?.closest<HTMLElement>(".item-panel");
  return () => restoreItemFocus(add(), panel);
}

/** Dismiss a requested overlay while its chunk loads. The overlay handles dismissal once mounted. */
export function dismissPending(
  trigger: HTMLElement | undefined, cancel: () => void,
  inside = (node: Node) => trigger?.contains(node) === true, pending = () => true,
): () => void {
  const controller = new AbortController();
  const { signal } = controller;
  const options = { capture: true, signal };
  const stop = (): void => controller.abort();
  const close = (focus = false): void => {
    stop();
    cancel();
    if (focus) restoreItemFocus(trigger);
  };
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || !pending()) return;
    e.preventDefault();
    close(true);
  }, options);
  document.addEventListener("pointerdown", (e) => {
    if (!pending() || (e.target instanceof Node && inside(e.target))) return;
    close();
    setTimeout(() => restoreItemFocus(trigger), 0);
  }, options);
  document.addEventListener("focusout", (e) => {
    if (!pending()) return;
    if (e.relatedTarget instanceof Node) {
      if (!inside(e.relatedTarget)) close();
    } else if (e.target instanceof Node && inside(e.target)) {
      setTimeout(() => {
        const active = document.activeElement;
        if (!signal.aborted && pending() && !(active && inside(active))) close(true);
      }, 0);
    }
  }, options);
  return stop;
}
