// The opener's lazy half (`itemOpener.ts`), loaded right after a
// view mounts, outside the first load: `Space` toggles the peek on the
// focused or hovered card. Closing an item restores the opener when focus
// would otherwise be lost. The effect and cleanups belong to the view.
import { createEffect, on, onCleanup } from "solid-js";
import { registerShortcut } from "../ui/shortcuts";
import type { Openable, OpenerOptions, OpenerState } from "./itemOpener";

export function attachOpenerKeys(o: OpenerOptions, s: OpenerState): void {
  createEffect(
    on(o.openKey, (key, before) => {
      if (key !== null || before === null || before === undefined) return;
      const back = s.focus.back;
      s.focus.back = null;
      // Once the view is shown again (it is inert under the page).
      queueMicrotask(() => {
        if (!back?.isConnected || o.drawer() === "mine") return;
        const active = document.activeElement;
        if (active?.isConnected && active !== document.body && active !== document.documentElement && !active.closest("#item-panel")) return;
        back.focus({ preventScroll: true });
      });
    }),
  );

  // The card under the pointer: Linear peeks the hovered row too.
  let hovered: string | null = null;
  const root = o.root();
  if (root !== undefined) {
    const over = (e: PointerEvent): void => {
      hovered = e.target instanceof Element ? (e.target.closest<HTMLElement>("[data-task]")?.dataset.task ?? null) : null;
    };
    const leave = (): void => {
      hovered = null;
    };
    root.addEventListener("pointerover", over);
    root.addEventListener("pointerleave", leave);
    onCleanup(() => {
      root.removeEventListener("pointerover", over);
      root.removeEventListener("pointerleave", leave);
    });
  }

  const target = (): Openable | undefined => {
    const active = document.activeElement;
    // From inside the peek, `Space` closes it, whatever card the pointer rests on.
    if (active?.id === "item-panel") return undefined;
    const focused = active instanceof HTMLElement && o.root()?.contains(active) ? active.closest<HTMLElement>("[data-task]")?.dataset.task : undefined;
    const id = focused ?? hovered ?? undefined;
    return id === undefined ? undefined : o.card(id);
  };
  /** Never from a button, link or field (their own `Space`): a card, the view or the peek. */
  const free = (): boolean => {
    const active = document.activeElement;
    if (active === null || active === document.body) return true;
    if (!(active instanceof HTMLElement)) return false;
    return (active.dataset.task !== undefined && o.root()?.contains(active) === true) || active.id === "item-panel" || active === o.root();
  };
  // The keyboard drag's pick-up, listed for the `?` sheet; the drag handles its own keys
  // (`dnd.ts`). the direct moves join it as `card.move.*`.
  onCleanup(registerShortcut({ id: "card.move.pick-up", key: "Shift+ ", scope: "card", label: "Pick up the card to move it", when: () => false, run: () => undefined }));
  onCleanup(
    registerShortcut({
      id: "item.peek",
      key: " ",
      scope: "board",
      label: "Peek",
      when: () => !s.pageOpen() && !o.busy() && free() && (o.openKey() !== null || target() !== undefined),
      run: () => {
        const item = target();
        if (o.openKey() !== null && (item === undefined || item.key === o.openKey())) o.close();
        else if (item !== undefined) s.open(item, "peek");
      },
    }),
  );
}
