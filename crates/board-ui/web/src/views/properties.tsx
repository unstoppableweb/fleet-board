// The property pickers' entry side (#29's priority
// picker before it): one menu at a time per view, opened by a card's
// priority icon or a single-key shortcut. The menus, a view's open-menu
// controller and the card's write target are a lazy chunk
// (`properties/lazy.ts`); only this loader, the shortcuts and the target
// lookup are in the first load.
//
// Shortcuts (the registry's guard leaves them alone while typing, in a
// dialog or in an open menu): S status, P priority, A owner, I assign to me,
// L labels, Shift P project. They act on the focused card; else on the open
// task when focus is in its panel; else on the hovered card; else on the
// open task.
import { createEffect, createSignal, getOwner, onCleanup, runWithOwner, Show, type JSX } from "solid-js";
import type { ItemId } from "../api/types";
import { registerShortcut } from "../ui/shortcuts";
import type { BoardCtx } from "./context";
import { withStyles } from "../lazyStyles";
import type { PropertyKind } from "./properties/model";
import type { PickerController } from "./properties/picker";

type MenuModule = typeof import("./properties/lazy");
let menuModule: Promise<MenuModule> | undefined;
/** The pickers' chunk (the item panel loads it too). */
export const loadPropertyMenu = (): Promise<MenuModule> => {
  menuModule ??= withStyles(() => import("./properties/lazy")).catch((error: unknown) => {
    // Forget the failure: the next pick imports again.
    menuModule = undefined;
    throw error;
  });
  return menuModule;
};

export interface PropertyPicker {
  /** Opens `kind`'s menu for a card at `anchor` (its priority icon, or the card itself). */
  pick(kind: PropertyKind, ctx: BoardCtx, id: ItemId, anchor: HTMLElement): void;
  /** "Assign to me" at once (`I`). */
  assignMe(ctx: BoardCtx, id: ItemId): void;
  /** The open menu, if any (rendered by the view; the menu portals itself). */
  menu(): JSX.Element;
}

const cardEl = (id: string): HTMLElement | null => document.querySelector<HTMLElement>(`[data-task="${CSS.escape(id)}"]`);

/**
 * One view's pickers: one menu at a time. `ids` gives a column's shown ids in
 * order (by its `data-status`), so focus can follow a card that a pick
 * re-sorted out of its column's rendered window.
 */
export function propertyPicker(notify: (text: string) => void, unauthorized: () => void, ids: (column: string) => readonly string[], unavailable?: () => boolean): PropertyPicker {
  const owner = getOwner();
  const [controller, setController] = createSignal<PickerController>();
  // The latest pick: a menu whose chunk arrives after another pick (or none) is wanted no more.
  let wanted = 0;
  createEffect(() => {
    if (!unavailable?.()) return;
    wanted += 1;
    controller()?.close();
  });
  onCleanup(() => {
    wanted += 1;
  });
  /** Loads the chunk unless the pick is dismissed meanwhile (Esc, a press) or another comes. */
  const whenLoaded = (id: ItemId, anchor: HTMLElement | undefined, then: (c: PickerController) => void): void => {
    if (unavailable?.()) return;
    const ticket = (wanted += 1);
    // Where focus was at the pick (a toolbar button, say, for a hovered card): it may stay there.
    const start = document.activeElement;
    // Nothing shows while the chunk loads, but Esc or any press dismisses the pick all the same.
    const cancel = (e: Event): void => {
      if (e instanceof KeyboardEvent && e.key !== "Escape") return;
      if (ticket === wanted) wanted += 1;
      stop();
    };
    const stop = (): void => {
      document.removeEventListener("keydown", cancel, true);
      document.removeEventListener("pointerdown", cancel, true);
    };
    document.addEventListener("keydown", cancel, true);
    document.addEventListener("pointerdown", cancel, true);
    void loadPropertyMenu().then(
      (mod) => {
        stop();
        // Another pick came since, it was dismissed, or focus moved on while the chunk loaded: nothing.
        const active = document.activeElement;
        const stillHere = active === start || active === null || active === document.body || cardEl(id)?.contains(active) === true || active === anchor;
        if (ticket !== wanted || !stillHere || (anchor !== undefined && !anchor.isConnected)) return;
        let c = controller();
        if (c === undefined) {
          c = runWithOwner(owner, () => mod.pickerController({ notify, unauthorized, ids }));
          if (c === undefined) return;
          setController(c);
        }
        then(c);
      },
      () => {
        stop();
        if (ticket === wanted) notify("Could not load the menu. Try again.");
      },
    );
  };
  return {
    pick: (kind, ctx, id, anchor) => whenLoaded(id, anchor, (c) => c.open(kind, ctx, id, anchor)),
    assignMe: (ctx, id) => whenLoaded(id, undefined, (c) => c.assignMe(ctx, id)),
    menu: () => <Show when={controller()}>{(c) => c().view()}</Show>,
  };
}

/** The open task's pickers (the item panel registers them while it is shown). */
export interface PanelSurface {
  open(kind: PropertyKind): void;
  assignMe(): void;
  contains(node: Node): boolean;
  blocked(): boolean;
}

let panelSurface: PanelSurface | null = null;
/** Registers the open item panel's pickers; returns the unregister function (a newer panel's stays). */
export function setPanelSurface(surface: PanelSurface): () => void {
  panelSurface = surface;
  return () => {
    if (panelSurface === surface) panelSurface = null;
  };
}

// The card under the pointer (a hovered card is a shortcut's target, as in Linear).
let hovered: HTMLElement | null = null;
let tracking = false;
const track = (e: MouseEvent): void => {
  hovered = e.target instanceof Element ? e.target.closest<HTMLElement>("[data-task]") : null;
};

/**
 * Registers the property shortcuts for a view. `ctxOf` names a card's board
 * context (one per board in the unified view). Returns the unregister function.
 */
export function propertyShortcuts(picker: PropertyPicker, ctxOf: (id: ItemId) => BoardCtx | undefined): () => void {
  if (!tracking) {
    document.addEventListener("mouseover", track);
    tracking = true;
  }
  type Target = { card: HTMLElement; ctx: BoardCtx; id: ItemId } | { panel: PanelSurface } | null;
  const cardTarget = (card: HTMLElement | null): Target => {
    const id = card?.dataset.task as ItemId | undefined;
    const ctx = id === undefined ? undefined : ctxOf(id);
    // A card on the move (a pointer drag) is no target.
    return card && id && ctx && ctx.dragging() === null ? { card, ctx, id } : null;
  };
  const target = (): Target => {
    const active = document.activeElement;
    if (panelSurface && active && panelSurface.contains(active)) return { panel: panelSurface };
    const focused = cardTarget(active instanceof Element ? active.closest<HTMLElement>("[data-task]") : null);
    if (focused) return focused;
    const under = cardTarget(hovered?.isConnected ? hovered : null);
    if (under) return under;
    return panelSurface ? { panel: panelSurface } : null;
  };
  /** The target, unless the property is not one it has (a project's project or parent): the key then does nothing. */
  const targetFor = (kind: PropertyKind | "assign"): Target => {
    const t = target();
    if (t !== null && "panel" in t && t.panel.blocked()) return null;
    if (t !== null && "ctx" in t && (kind === "project" || kind === "parent") && t.ctx.store.card(t.id)?.kind !== "task") return null;
    return t;
  };
  const bind = (id: string, key: string, label: string, kind: PropertyKind | "assign"): (() => void) =>
    registerShortcut({
      id,
      key,
      scope: "card",
      label,
      when: () => targetFor(kind) !== null,
      run: () => {
        const t = targetFor(kind);
        if (t === null) return;
        if ("panel" in t) return kind === "assign" ? t.panel.assignMe() : t.panel.open(kind);
        if (kind === "assign") return picker.assignMe(t.ctx, t.id);
        picker.pick(kind, t.ctx, t.id, kind === "priority" ? (t.card.querySelector<HTMLElement>(".prio-btn") ?? t.card) : t.card);
      },
    });
  const off = [
    bind("item.status", "s", "Change status", "status"),
    bind("item.priority", "p", "Change priority", "priority"),
    bind("item.owner", "a", "Assign to…", "owner"),
    bind("item.assign-me", "i", "Assign to me", "assign"),
    bind("item.labels", "l", "Change labels", "labels"),
    bind("item.project", "Shift+p", "Set project", "project"),
  ];
  return () => {
    for (const unregister of off) unregister();
  };
}
