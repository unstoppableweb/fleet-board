import { createContext, createEffect, createMemo, createSignal, on, onCleanup, Show, type JSX } from "solid-js";
import type { ApiClient } from "../api/client";
import type { ConnectionState } from "../api/sse";
import type { Identity } from "../session";
import { hasFavorites } from "../features";
import { readPreference } from "../settings";
import { IconButton } from "../ui/Button";
import { BoardsIcon, CloseIcon } from "../ui/icons";
import { wrapTab } from "../ui/layers";
import { registerShortcut } from "../ui/shortcuts";
import { InboxButton, type InboxUi } from "./Inbox";
import { SignedIn } from "./SignedIn";
import { WaitingEntry, type WaitingUi } from "./Waiting";
import { lazyPanel } from "./lazy";
import { navWidth, WIDTH_KEY } from "./navWidth";

const LeftNav = lazyPanel(() => import("./LeftNav").then((module) => module.default), "the navigation", undefined, true);

interface Account {
  pageOpen?: () => boolean;
  connection: ConnectionState | undefined;
  unavailable?: boolean;
  activity: boolean | undefined;
  toggle(): void;
}

export const Navigation = createContext<{
  favoritesInbox: InboxUi | null;
  loadBoards(): void;
  bind(next?: Account, previous?: Account): void;
  opener(): JSX.Element;
}>();

const STATE_LABEL: Record<ConnectionState, string> = {
  connecting: "Connecting…",
  live: "Live",
  reconnecting: "Reconnecting…",
  offline: "Offline",
};

export function Shell(props: {
  client: ApiClient;
  identity: Identity;
  inbox: InboxUi | null;
  waiting: WaitingUi | null;
  route: { view: string | null; board?: { id?: string }; settings: string | null; item: number | null; unifiedItem: { slug: string } | null };
  listedItem: boolean;
  isCurrent: (hash: string) => boolean;
  alias?: string;
  onUnauthorized: () => void;
  children: JSX.Element;
}): JSX.Element {
  const desktop = matchMedia("(min-width: 900px)");
  const [wide, setWide] = createSignal(desktop.matches);
  const [drawer, setDrawer] = createSignal(false);
  const [account, setAccount] = createSignal<Account>();
  const pageOpen = () => account()?.pageOpen?.();
  const [requested, request] = createSignal(false);
  const loadBoards = () => request(true);
  const loaded = createMemo((before: boolean) => before || drawer() || (wide() && (requested() || (props.route.item === null && !props.listedItem) || !!account()?.unavailable)), false);
  const view = () => pageOpen() && props.route.unifiedItem
    ? `${props.route.view === "favorites/projects" ? "project" : "task"} ${props.route.unifiedItem.slug}` : props.route.view;
  const taskLink = (scope: "mine" | "unified", label: string) => (
    <a class="nav-row" href={`#/${scope}`} aria-current={view() === scope ? "page" : undefined}>{label}</a>
  );
  let nav!: HTMLElement;
  let opener: HTMLButtonElement | undefined;
  let content!: HTMLDivElement;
  const skip = (): void => {
    setDrawer(false);
    queueMicrotask(() => (content.querySelector<HTMLElement>(pageOpen() ? "#item-panel" : "h1") ?? content).focus());
  };
  const close = (): void => {
    setDrawer(false);
    queueMicrotask(() => opener?.focus());
  };
  const enter = (): void => {
    if (!wide()) {
      props.inbox?.setOpen(false);
      if (account()?.activity) account()?.toggle();
      setDrawer(true);
    }
    queueMicrotask(() => {
      if (!wide() && !drawer()) return;
      if (!nav.getClientRects().length) return content.focus();
      const current = nav.querySelector<HTMLElement>('[aria-current="page"], [data-current][aria-expanded="false"]');
      (current ?? nav.querySelector<HTMLElement>(".nav-row:not([aria-disabled=true])"))?.focus();
    });
  };
  const resize = (): void => {
    const active = document.activeElement;
    const inside = nav.contains(active);
    setWide(desktop.matches);
    setDrawer(false);
    if (!wide() && inside) close();
    if (wide() && (active === opener || (inside && !active?.isConnected))) {
      enter();
    }
  };
  desktop.addEventListener("change", resize);
  onCleanup(() => desktop.removeEventListener("change", resize));
  const overlay = () => [...document.querySelectorAll('[aria-modal=true]:not(.nav-slot), [data-ui-layer]:not([role=tooltip]), [role=menu]')]
    .some((node) => !node.closest("[inert], [hidden]") && node.getClientRects().length);
  onCleanup(registerShortcut({
    id: "nav.focus", key: "[", scope: "global", label: "Focus navigation",
    when: () => !drawer() && !nav.contains(document.activeElement) && !!(wide() ? nav : opener)?.getClientRects().length &&
      !overlay() && !document.querySelector(".is-dragging"),
    run: enter,
  }));
  createEffect(on(() => props.route, () => {
    if (drawer() || nav.contains(document.activeElement)) {
      props.inbox?.setOpen(false);
      skip();
    }
  }, { defer: true }));
  createEffect(on(pageOpen, (open) => {
    if (drawer() && open) {
      if (document.activeElement === document.body || nav.contains(document.activeElement)) skip();
      else setDrawer(false);
    }
  }));
  createEffect(() => {
    if (props.inbox?.open() || account()?.activity) setDrawer(false);
  });
  const keyboard = (event: KeyboardEvent): void => {
    if (!drawer() || event.defaultPrevented || event.cancelBubble) return;
    if (event.key !== "Escape" && event.key !== "Tab") return;
    if (overlay()) return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      const toggle = nav.querySelector<HTMLButtonElement>("button:has(+ .settings-menu)");
      if (toggle) {
        toggle.click();
        toggle.focus();
      } else close();
    } else if (document.activeElement === document.body) {
      event.preventDefault();
      enter();
    } else wrapTab(event, nav);
  };
  document.addEventListener("keydown", keyboard);
  onCleanup(() => document.removeEventListener("keydown", keyboard));
  const openButton = () => <Show when={!wide()}><IconButton ref={(node) => { opener = node; }} label="Open navigation" shortcut="["
    icon={BoardsIcon} aria-controls="left-nav" aria-expanded={drawer()} onClick={enter} testid="nav-open" /></Show>;
  return (
    <Navigation.Provider value={{
      favoritesInbox: props.client.agent && hasFavorites(props.client.manifest) ? props.inbox : null,
      bind(next, previous) { setAccount((current) => !previous || previous === current ? next : current); },
      loadBoards,
      opener: openButton,
    }}>
      <div class="shell">
        <div class="nav-slot" hidden={!drawer() && !wide()} role={drawer() ? "dialog" : undefined}
          ref={(slot) => slot.style.setProperty("--nav-width", `${navWidth(readPreference(WIDTH_KEY).widthPx, Infinity)}px`)}
          aria-modal={drawer() || undefined} aria-label={drawer() ? "Navigation" : undefined}
          onClick={(event) => {
            if (event.target === event.currentTarget && drawer()) close();
          }}>
          <nav ref={nav} id="left-nav" class="left-nav" aria-label="Boards and views" data-testid="left-nav"
            onClick={(event) => {
              const link = event.target instanceof Element && event.target.closest("a");
              if (drawer() && link && props.isCurrent(link.hash)) close();
            }}>
            <div class="nav-head">
              <a class="brand" href="#/" aria-label="Board list" title="All boards"><BoardsIcon />fleet-board</a>
              <Show when={drawer()}><IconButton label="Close navigation" icon={CloseIcon} onClick={close} /></Show>
            </div>
            <Show when={props.inbox}>{(inbox) => <InboxButton inbox={inbox()} />}</Show>
            {props.client.agent && taskLink("mine", "My tasks")}
            <WaitingEntry waiting={props.waiting} identity={props.identity} manifest={props.client.manifest} current={view() === "waiting"} />
            {taskLink("unified", "All tasks")}
            <button type="button" class="nav-skip" onClick={skip}>Skip to content</button>
            <Show when={loaded()}>
              <LeftNav client={props.client} inbox={props.inbox} view={props.alias ?? view()} route={props.route} wide={wide()} pageOpen={pageOpen()}
                connection={account()?.connection} reconnecting={props.identity === "reconnecting"}
                onUnauthorized={props.onUnauthorized} />
            </Show>
            <Show when={props.client.agent}>
              {(agent) => <SignedIn agent={agent()} activity={account()?.activity} toggle={() => account()?.toggle()} />}
            </Show>
            <Show when={account()?.connection}>
              {(state) => (
                <span class="nav-row conn" data-testid="connection" data-state={state()} role="status" title={STATE_LABEL[state()]}>
                  <span class="ui-dot" aria-hidden="true" />{STATE_LABEL[state()]}
                </span>
              )}
            </Show>
          </nav>
        </div>
        <div class="nav-content" tabindex="-1" ref={content} inert={drawer()}>
          <Show when={!account()}>{openButton()}</Show>
          {props.children}
        </div>
      </div>
    </Navigation.Provider>
  );
}
