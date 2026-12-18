import { useContext, createEffect, createSignal, onCleanup, Show, type Accessor, type JSX, type Setter } from "solid-js";
import type { ApiClient } from "../api/client";
import { Navigation } from "./Navigation";
import type { ConnectionState } from "../api/sse";
import { withStyles } from "../lazyStyles";
import { navigateAnyway, navigationBlocked } from "../navGuard";
import { redactText } from "../safeLinks";
import type { Identity } from "../session";
import { MoreIcon } from "../ui/icons";
import type { MenuItem } from "../ui/Menu";
import type { InboxUi } from "./Inbox";
import type { WaitingUi } from "./Waiting";
import { lazyPanel } from "./lazy";

export const BoardActivityPanel = lazyPanel(() => import("./BoardActivity").then((m) => m.default), "activity");
export type Drawer = "instructions" | "activity" | "members" | "mine" | null;

/** The shared top bar across every view (docs/design/views.md, "The top bar"). */
export function Topbar(props: {
  client: ApiClient;
  identity: Identity;
  title: JSX.Element;
  titleTooltip?: string;
  afterTitle?: JSX.Element;
  actions?: JSX.Element;
  waiting?: WaitingUi | null;
  inbox: InboxUi | null;
  connection?: ConnectionState;
  drawer?: [Accessor<Drawer>, Setter<Drawer>];
  itemExit?: () => string | undefined;
}): JSX.Element {
  const [drawer, setDrawer] = props.drawer ?? createSignal<Drawer>(null);
  const mine = () => drawer() === "mine";
  const enabled = () => props.identity === "signed-in" && props.client.manifest?.features.includes("activity.filters");
  const toggle = (): void => {
    if (mine()) return void setDrawer(null);
    const to = props.itemExit?.();
    const open = (): void => {
      if (to) navigateAnyway(to);
      props.inbox?.setOpen(false);
      setDrawer("mine");
    };
    if (!to || !navigationBlocked(to, open)) open();
  };
  createEffect(() => {
    if (props.inbox?.open()) setDrawer(null);
  });
  const nav = useContext(Navigation);
  const account = {
    get connection() { return props.connection; },
    get activity() { return enabled() ? mine() : undefined; },
    toggle,
  };
  nav?.bind(account);
  onCleanup(() => nav?.bind(undefined, account));
  return (
    <>
      <header class="topbar">
        {nav?.opener()}
        <h1 tabindex="-1" class="board-name" title={props.titleTooltip}>
          {props.title}
        </h1>
        {props.afterTitle}
        <span class="spacer" />
        {props.actions}
      </header>
      <Show when={mine() && enabled() && props.itemExit?.() === undefined && props.client.agent?.id} keyed>
        {(_id) => <BoardActivityPanel
          mine
          rpc={props.client.rpc}
          features={props.client.manifest?.features}
          close={() => setDrawer(null)}
        />}
      </Show>
    </>
  );
}

/** A self-clearing redacted toast banner for a view. */
export function createToast(role: "alert" | "status" = "alert", redactOnNotify = true) {
  const [toast, setToast] = createSignal<string | null>(null);
  let timer: ReturnType<typeof setTimeout> | undefined;
  return {
    dispose: (): void => clearTimeout(timer),
    notify(text: string): void {
      // Scanned when it is added: the toast's text, its live region and any copy of it.
      setToast(redactOnNotify ? redactText(text) : text);
      clearTimeout(timer);
      timer = setTimeout(() => setToast(null), 5000);
    },
    view: () => (
      <Show when={toast()}>
        {(text) => (
          <div class="toast" role={role} data-testid="toast">
            {redactText(text())}
          </div>
        )}
      </Show>
    ),
  };
}

/** What the lazy menu gets. */
export interface TopbarMoreMenuProps {
  items: readonly MenuItem[];
  anchor: () => HTMLElement | undefined;
  autoFocus: "first" | "last" | "list";
  onSelect: (item: MenuItem) => void | "keep";
  closed: () => void;
}

type MenuComponent = (props: TopbarMoreMenuProps) => JSX.Element;
let menuModule: Promise<MenuComponent> | undefined;
const loadMenu = (): Promise<MenuComponent> => {
  menuModule ??= withStyles(() => import("./TopbarMoreMenu")).then(
    (m) => m.default,
    (error: unknown) => {
      // Forget the failure: the next press imports again.
      menuModule = undefined;
      throw error;
    },
  );
  return menuModule;
};

/**
 * The ⋯ menu button (shown below 1100 px). P1b's `Menu` (a synchronous
 * source) loads on the first open: Enter, Space or Down opens on the first
 * row, Up on the last, a click with the list focused; Esc or a pick gives
 * focus back here.
 */
export function TopbarMore(props: { items: () => readonly MenuItem[]; onSelect: (item: MenuItem) => void | "keep" }): JSX.Element {
  const [open, setOpen] = createSignal<{ Menu: MenuComponent; how: "first" | "last" | "list" } | null>(null);
  let trigger: HTMLButtonElement | undefined;
  let wanted = 0;
  const show = (how: "first" | "last" | "list"): void => {
    const ticket = (wanted += 1);
    // Nothing shows while the chunk loads, but Esc, a press elsewhere or focus moving on dismisses it all the same.
    const cancel = (e: Event): void => {
      if (e instanceof KeyboardEvent && e.key !== "Escape") return;
      if (e.target instanceof Node && trigger?.contains(e.target) === true && e.type !== "keydown") return;
      if (ticket === wanted) wanted += 1;
      stop();
    };
    const stop = (): void => {
      document.removeEventListener("keydown", cancel, true);
      document.removeEventListener("pointerdown", cancel, true);
      document.removeEventListener("focusin", cancel, true);
    };
    document.addEventListener("keydown", cancel, true);
    document.addEventListener("pointerdown", cancel, true);
    document.addEventListener("focusin", cancel, true);
    void loadMenu().then(
      (Menu) => {
        stop();
        const active = document.activeElement;
        const stillHere = active === null || active === document.body || active === trigger;
        if (ticket === wanted && stillHere && trigger?.isConnected === true) setOpen({ Menu, how });
      },
      () => stop(),
    );
  };
  onCleanup(() => {
    wanted += 1;
  });
  return (
    <>
      <button
        ref={trigger}
        type="button"
        class="tool topbar-more"
        data-testid="topbar-more"
        aria-label="More actions"
        title="More actions"
        aria-haspopup="menu"
        aria-expanded={open() !== null}
        onClick={() => {
          if (open() === null) return show("list");
          wanted += 1;
          setOpen(null);
        }}
        onKeyDown={(e) => {
          if (open() !== null) return;
          if (e.key === "Enter" || e.key === " " || e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            show(e.key === "ArrowUp" ? "last" : "first");
          }
        }}
      >
        <MoreIcon />
      </button>
      <Show when={open()}>
        {(o) => {
          // Held as a value: the menu calls back (focus return) after it has closed.
          const Menu = o().Menu;
          const how = o().how;
          return <Menu items={props.items()} anchor={() => trigger} autoFocus={how} onSelect={props.onSelect} closed={() => setOpen(null)} />;
        }}
      </Show>
    </>
  );
}
