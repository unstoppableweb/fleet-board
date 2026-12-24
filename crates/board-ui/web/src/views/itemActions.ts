import { createEffect, createMemo, on, type Accessor } from "solid-js";

export type ItemAction = "parent" | "prs" | "deps" | "relate" | "duplicate" | "fields" | "links" | "move";
export type ItemActionCommand = { id: ItemAction; trigger: HTMLElement };
export type ItemActionRequest = Accessor<ItemActionCommand | undefined>;

/** Leave a loaded section mounted so later menu actions and live updates keep its drafts. */
export function showSection(needed: () => boolean): Accessor<boolean> {
  return createMemo((shown) => shown || needed(), false);
}

export function onItemAction(action: ItemActionRequest, id: ItemAction, frozen: () => boolean, run: (trigger: HTMLElement) => void): void {
  createEffect(on(action, (request) => {
    if (request?.id === id && !frozen()) run(request.trigger);
  }));
}

export function restoreItemFocus(trigger?: HTMLElement): void {
  const at = document.activeElement;
  if (at === document.body || at?.getAttribute("data-testid") === "item-panel") trigger?.focus();
}

/** Dismiss a requested overlay while its chunk loads. The overlay handles dismissal once mounted. */
export function dismissPending(
  trigger: HTMLElement | undefined, cancel: () => void,
  inside = (node: Node) => trigger?.contains(node) === true, pending = () => true,
): () => void {
  const controller = new AbortController();
  const options = { capture: true, signal: controller.signal };
  let blur = 0;
  const stop = (): void => {
    controller.abort();
    clearTimeout(blur);
  };
  const close = (): void => {
    stop();
    cancel();
  };
  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || !pending()) return;
    e.preventDefault();
    close();
    restoreItemFocus(trigger);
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
      clearTimeout(blur);
      blur = window.setTimeout(() => {
        if (!pending() || (document.activeElement && inside(document.activeElement))) return;
        close();
        restoreItemFocus(trigger);
      }, 0);
    }
  }, options);
  return stop;
}
