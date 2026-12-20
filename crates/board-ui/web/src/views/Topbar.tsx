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
  inbox: InboxUi | null;
  connection?: ConnectionState;
  unavailable?: boolean;
  drawer?: [Accessor<Drawer>, Setter<Drawer>];
  itemExit?: () => string | undefined;
  pageOpen?: Accessor<boolean>;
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
    pageOpen: props.pageOpen,
    get connection() { return props.connection; },
    get unavailable() { return props.unavailable; },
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
          viewer={props.client.agent}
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

type MenuComponent = typeof import("../ui/Menu").Menu;

/**
 * The ⋯ menu button. P1b's `Menu` (a synchronous
 * source) loads on the first open: Enter, Space or Down opens on the first
 * row, Up on the last, a click with the list focused; Esc or a pick gives
 * focus back here.
 */
export function TopbarMore(props: { items: () => readonly MenuItem[]; onSelect: (item: MenuItem) => void | "keep" }): JSX.Element {
  const [open, setOpen] = createSignal<{ Menu: MenuComponent; how: "first" | "last" | "list" } | null>(null);
  let trigger: HTMLButtonElement | undefined;
  let pending: AbortController | undefined;
  const show = (how: "first" | "last" | "list"): void => {
    pending?.abort();
    const request = pending = new AbortController();
    const cancel = (event: Event): void => {
      if (event instanceof KeyboardEvent ? event.key === "Escape" : event.target instanceof Node && !trigger?.contains(event.target)) {
        request.abort();
      }
    };
    for (const type of ["keydown", "pointerdown", "focusin"]) {
      document.addEventListener(type, cancel, { capture: true, signal: request.signal });
    }
    void withStyles(() => import("../ui/Menu")).then(({ Menu }) => {
      const active = document.activeElement;
      if (!request.signal.aborted && trigger?.isConnected && (!active || active === document.body || active === trigger)) {
        setOpen({ Menu, how });
      }
      request.abort();
    }, () => request.abort());
  };
  onCleanup(() => pending?.abort());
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
        onClick={() => open() ? setOpen(null) : show("list")}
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
        {(state) => {
          const { Menu, how } = state();
          const anchor = () => trigger;
          return <Menu open anchor={anchor} returnFocus={anchor} placement="bottom-end" label="More actions"
            testid="topbar-more-menu" items={props.items()} autoFocus={how} onSelect={props.onSelect}
            onOpenChange={(visible) => { if (!visible) setOpen(null); }} />;
        }}
      </Show>
    </>
  );
}
