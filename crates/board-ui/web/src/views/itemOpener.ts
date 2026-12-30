// How a view opens its items, shared by the board
// and the unified view: a click or Enter opens the task page, `Space` the
// peek (the side panel). Closing either restores focus to the card if needed.
// The page covers the view, which stays mounted under it, so its scroll,
// filter and selection are as they were when it closes.
//
// Only the open intent is here, in the first load. The keys (`Space`), the
// pointer and the focus's return load right after the view mounts
// (`itemOpenerKeys.ts`).
import { createComputed, createSignal, getOwner, on, onCleanup, onMount, runWithOwner, untrack, type Accessor } from "solid-js";
import type { Drawer } from "./Topbar";

/** An item a view can open: its key (unique in the view) and the navigation to it. */
export interface Openable {
  key: string;
  go: () => void;
}

export type ItemLayout = "page" | "peek";

/** What the task page needs to walk the view it came from: the open key, the shown order and the opener. */
export interface PageWalk {
  key: Accessor<string | null>;
  order: () => Iterable<string>;
  /** Keep the selected row for stepping but hide its ordinal. */
  anchorOnly?: Accessor<boolean>;
  card: (id: string) => Openable | undefined;
  open: (item: Openable) => void;
}

export interface OpenerOptions {
  root: () => HTMLElement | undefined;
  drawer: Accessor<Drawer>;
  /** The open item's key, null when none is open. */
  openKey: Accessor<string | null>;
  /** The item a card (its `data-task` id) opens. */
  card: (id: string) => Openable | undefined;
  /** The view's shown cards (`data-task` ids), in order. */
  order: () => Iterable<string>;
  close: () => void;
  /** Another layer of the view owns the keys now (a dialog, a drop prompt, settings). */
  busy: () => boolean;
}

export interface ItemOpener {
  /** How the open item shows: the page, unless this view opened it as the peek. */
  layout: () => ItemLayout;
  /** The task page covers the view: its own keys and controls wait under it. */
  pageOpen: () => boolean;
  open: (item: Openable, as?: ItemLayout) => void;
  /** The panel tells when it is up: until then (its chunk loads, or failed) the view stays usable. */
  shown: (up: boolean) => void;
  /** The view's shown order, for the page's previous and next (computed in the page's lazy chunk). */
  walk: PageWalk;
}

/** What the lazy half (`itemOpenerKeys`) shares with this one. */
export interface OpenerState {
  pageOpen: () => boolean;
  open: (item: Openable, as?: ItemLayout) => void;
  /** The card focused when an item opened, available for focus return on close. */
  focus: { back: HTMLElement | null };
}

export function itemOpener(o: OpenerOptions): ItemOpener {
  // `was`: the layout the open item had when `open()` asked for another, kept until the key changes,
  // so a peek of another card never shows the current one as the page (with the view inert) meanwhile.
  const [opened, setOpened] = createSignal<{ key: string; layout: ItemLayout; was: ItemLayout } | null>(null);
  const layout = (): ItemLayout => {
    const want = opened();
    const key = o.openKey();
    if (want === null || key === null) return "page";
    return want.key === key ? want.layout : want.was;
  };
  // Only once the page is up, so a page whose chunk loads or failed never leaves the view inert
  // with nothing to close it (the view's Space and Back still close the item then).
  const [up, setUp] = createSignal(0);
  const pageOpen = (): boolean => up() > 0 && o.openKey() !== null && layout() === "page";
  // The intent holds only for the opening it was made for: a close, a link, Back or Quick open
  // (any change of the open item but `open()`'s own) forgets it, so that item opens as the page.
  createComputed(
    on(
      o.openKey,
      (key) => {
        if (untrack(opened)?.key !== key) setOpened(null);
      },
      { defer: true },
    ),
  );
  const focus: OpenerState["focus"] = { back: null };
  const open = (item: Openable, as: ItemLayout = "page"): void => {
    const active = document.activeElement;
    if (active instanceof HTMLElement && active.dataset.task !== undefined && o.root()?.contains(active)) focus.back = active;
    setOpened({ key: item.key, layout: as, was: untrack(layout) });
    item.go();
  };
  const owner = getOwner();
  let alive = true;
  onCleanup(() => (alive = false));
  onMount(() => {
    void import("./itemOpenerKeys").then(
      (keys) => {
        if (alive) runWithOwner(owner, () => keys.attachOpenerKeys(o, { pageOpen, open, focus }));
      },
      // Without it a click and Enter still open the page; only `Space` and the focus's return wait.
      () => undefined,
    );
  });
  return { layout, pageOpen, open, shown: (on) => setUp((n) => n + (on ? 1 : -1)), walk: { key: o.openKey, order: o.order, card: o.card, open: (item) => open(item) } };
}
