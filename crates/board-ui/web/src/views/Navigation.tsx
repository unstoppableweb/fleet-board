import { createContext, createEffect, createMemo, createSignal, on, onCleanup, Show, useContext, type JSX } from "solid-js";
import type { ApiClient } from "../api/client";
import type { ConnectionState } from "../api/sse";
import type { Identity } from "../session";
import { allowsBoardSelfJoin, hasFavorites, hasFavoritesView, hasFindItems } from "../features";
import { readPreference } from "../settings";
import { IconButton } from "../ui/Button";
import { AllTasksIcon, BoardsIcon, CloseIcon, MyTasksIcon, StarIcon } from "../ui/icons";
import { wrapTab } from "../ui/layers";
import { registerShortcut } from "../ui/shortcuts";
import { FindPr } from "./FindPr";
import { InboxButton, type InboxUi } from "./Inbox";
import { SettingsMenu, SignedOut } from "./NavAccount";
import { hasPullRequests } from "./PullRequests";
import { SignedIn } from "./SignedIn";
import { WaitingEntry, type WaitingUi } from "./Waiting";
import { lazyPanel } from "./lazy";
import { navWidth, WIDTH_KEY } from "./navWidth";

const LeftNav = lazyPanel(() => import("./LeftNav").then((module) => module.default), "the board tree");
export const SECTIONS = "board.nav.sections.v1";

export const NavTriangle = () => <svg class="nav-disclosure" viewBox="0 0 8 8" aria-hidden="true"><path d="M0 2h8L4 7Z" fill="currentColor" /></svg>;

interface Account {
  pageOpen?: () => boolean;
  connection: ConnectionState | undefined;
  unavailable?: boolean;
  activity: boolean | undefined;
  toggle(): void;
}

export const Navigation = createContext<{
  client: ApiClient;
  favoritesInbox: InboxUi | null;
  loadBoards(): void;
  notify(text: string): void;
  bind(next?: Account, previous?: Account): void;
}>();

export const loadBoardsOnFailure = () => useContext(Navigation)?.loadBoards();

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
  notify: (text: string) => void;
  children: JSX.Element;
}): JSX.Element {
  const desktop = matchMedia("(min-width: 900px)");
  const [wide, setWide] = createSignal(desktop.matches);
  const [drawer, setDrawer] = createSignal(false);
  const navVisible = () => wide() || drawer();
  const [account, setAccount] = createSignal<Account>();
  const [searchScope, setSearchScope] = createSignal(1);
  const { client, inbox, identity, waiting, onUnauthorized } = props;
  const { agent, manifest } = client;
  const searchKey = () => {
    inbox?.tick();
    return searchScope() + (inbox?.controller.accessEpoch ?? 0);
  };
  const pageOpen = () => account()?.pageOpen?.();
  const [requested, request] = createSignal(false);
  const loadBoards = () => request(true);
  const loaded = createMemo((before: boolean) => before || drawer() || (wide() && (requested() || (props.route.item === null && !props.listedItem) || !!account()?.unavailable)), false);
  const view = () => !(pageOpen() && props.route.unifiedItem) && props.route.view?.split("/")[0];
  const viewLink = (scope: "mine" | "unified" | "favorites", label: string, icon: () => JSX.Element) => (
    <a class="nav-row" href={`#/${scope}`} aria-current={view() === scope ? "page" : undefined}>{icon()}{label}</a>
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
      inbox?.setOpen(false);
      if (account()?.activity) account()?.toggle();
      setDrawer(true);
    }
    queueMicrotask(() => {
      if (!navVisible()) return;
      const current = nav.querySelector<HTMLElement>('[aria-current="page"], [data-current][aria-expanded="false"]');
      const collapsed = current?.closest("details:not([open])")?.querySelector("summary");
      (collapsed ?? current ?? nav.querySelector<HTMLElement>(".nav-row:not([aria-disabled=true])"))?.focus();
    });
  };
  const resize = (): void => {
    const active = document.activeElement;
    const inside = nav.contains(active);
    setWide(desktop.matches);
    setDrawer(false);
    if (!wide() && inside) close();
    if (wide() && (active === opener || (inside && !active?.isConnected))) enter();
  };
  desktop.addEventListener("change", resize);
  onCleanup(() => desktop.removeEventListener("change", resize));
  const overlay = () => [...document.querySelectorAll('[aria-modal=true]:not(.nav-slot), [data-ui-layer]:not([role=tooltip]), [role=menu]')]
    .some((node) => !node.closest("[inert], [hidden]") && node.getClientRects().length);
  onCleanup(registerShortcut({
    id: "nav.focus", key: "[", scope: "global", label: "Focus navigation",
    when: () => !drawer() && !nav.contains(document.activeElement) && !overlay() && !document.querySelector(".is-dragging"),
    run: enter,
  }));
  createEffect(on(() => props.route, () => {
    if (drawer() || nav.contains(document.activeElement)) {
      inbox?.setOpen(false);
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
    if (inbox?.open() || account()?.activity) setDrawer(false);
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
  return (
    <Navigation.Provider value={{
      client,
      favoritesInbox: agent && hasFavorites(manifest) ? inbox : null,
      bind(next, previous) { setAccount((current) => !previous || previous === current ? next : current); },
      loadBoards,
      notify: props.notify,
    }}>
      <div class="shell">
        <div class="nav-slot" hidden={!navVisible()} role={drawer() ? "dialog" : undefined}
          ref={(slot) => slot.style.setProperty("--nav-width", `${navWidth(readPreference(WIDTH_KEY).widthPx, Infinity)}px`)}
          aria-modal={drawer() || undefined} aria-label={drawer() ? "Navigation" : undefined}
          onClick={({ target, currentTarget }) => {
            if (!drawer()) return;
            const link = target instanceof Element && target.closest("a");
            if (target === currentTarget || (link && props.isCurrent(link.hash))) close();
          }}>
          <nav ref={nav} id="left-nav" class="left-nav" aria-label="Boards and views" data-testid="left-nav">
            <div class="nav-head">
              <a class="brand" href="#/" aria-label="Board list" title="All boards"><BoardsIcon />fleet-board</a>
              <Show when={drawer()}><IconButton label="Close navigation" icon={CloseIcon} onClick={close} /></Show>
            </div>
            <details open onToggle={(event) => { if (!event.currentTarget.open) inbox?.setOpen(false); }}>
              <summary class="nav-row nav-heading">Workspace<NavTriangle /></summary>
              {inbox && <InboxButton inbox={inbox} />}
              {agent && viewLink("mine", "My tasks", MyTasksIcon)}
              <WaitingEntry waiting={waiting} identity={identity} manifest={manifest} current={view() === "waiting"} />
              {viewLink("unified", "All tasks", AllTasksIcon)}
              <Show when={hasPullRequests(manifest) && hasFindItems(manifest) && searchKey()} keyed>
                {(_scope) => <FindPr rpc={client.rpc} remember={allowsBoardSelfJoin(manifest?.features)} onUnauthorized={onUnauthorized} />}
              </Show>
            </details>
            <button type="button" class="nav-skip" onClick={skip}>Skip to content</button>
            <Show when={agent && inbox && hasFavoritesView(manifest)}>
              <details open>
                <summary class="nav-row nav-heading">Favorites<NavTriangle /></summary>
                {viewLink("favorites", "Favorites", () => StarIcon(false))}
              </details>
            </Show>
            <Show when={loaded()}>
              <LeftNav client={client} inbox={inbox} view={props.alias ?? props.route.view} route={props.route} wide={wide()} pageOpen={pageOpen()}
                visible={navVisible()} connection={account()?.connection} setSearchScope={setSearchScope}
                onUnauthorized={onUnauthorized} />
            </Show>
            <SettingsMenu />
            {agent ? <SignedIn agent={agent} activity={account()?.activity} toggle={() => account()?.toggle()} />
              : <SignedOut reconnecting={identity === "reconnecting"} />}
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
          <Show when={!wide()}><IconButton ref={(node) => { opener = node; }} label="Open navigation" shortcut="["
            icon={BoardsIcon} aria-controls="left-nav" aria-expanded={drawer()} onClick={enter} testid="nav-open" /></Show>
          {props.children}
        </div>
      </div>
    </Navigation.Provider>
  );
}
