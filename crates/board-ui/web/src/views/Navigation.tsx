import { createContext, createEffect, createMemo, createSignal, on, onCleanup, Show, type JSX } from "solid-js";
import type { ApiClient } from "../api/client";
import type { ConnectionState } from "../api/sse";
import type { Identity } from "../session";
import { readPreference } from "../settings";
import { IconButton } from "../ui/Button";
import { BoardsIcon, CloseIcon } from "../ui/icons";
import { registerShortcut } from "../ui/shortcuts";
import { InboxButton, type InboxUi } from "./Inbox";
import { SignedIn } from "./SignedIn";
import { WaitingEntry, type WaitingUi } from "./Waiting";
import { lazyPanel } from "./lazy";
import { navWidth, WIDTH_KEY } from "./navWidth";

const LeftNav = lazyPanel(() => import("./LeftNav").then((module) => module.default), "the navigation");

interface Account {
  connection: ConnectionState | undefined;
  activity: boolean | undefined;
  toggle(): void;
}

export const Navigation = createContext<{
  bind(next?: Account, previous?: Account): void;
  opener(): JSX.Element;
}>();

const STATE_LABEL: Record<ConnectionState, string> = {
  connecting: "Connecting…",
  live: "Live",
  reconnecting: "Reconnecting…",
  offline: "Offline",
};

function Connection(props: { state: ConnectionState }): JSX.Element {
  return (
    <span class="conn" data-testid="connection" data-state={props.state} role="status" title={STATE_LABEL[props.state]}>
      <span class="conn-dot" aria-hidden="true" />
      <span class="conn-label">{STATE_LABEL[props.state]}</span>
    </span>
  );
}

export function Shell(props: {
  client: ApiClient;
  identity: Identity;
  inbox: InboxUi | null;
  waiting: WaitingUi | null;
  route: { view: string | null; settings: string | null };
  alias?: string;
  wanted: boolean;
  onUnauthorized: () => void;
  children: JSX.Element;
}): JSX.Element {
  const desktop = matchMedia("(min-width: 900px)");
  const [wide, setWide] = createSignal(desktop.matches);
  const [drawer, setDrawer] = createSignal(false);
  const [account, setAccount] = createSignal<Account>();
  const [width, setWidth] = createSignal(navWidth(readPreference(WIDTH_KEY).widthPx, Infinity));
  const loaded = createMemo((before: boolean) => before || drawer() || (props.wanted && wide()), false);
  const view = () => props.route.view;
  let nav!: HTMLElement;
  let opener: HTMLButtonElement | undefined;
  let content!: HTMLDivElement;
  const skip = (): void => {
    setDrawer(false);
    queueMicrotask(() => (content.querySelector<HTMLElement>("h1") ?? content).focus());
  };
  const close = (): void => {
    setDrawer(false);
    opener?.focus();
  };
  const enter = (): void => {
    if (!wide()) setDrawer(true);
    queueMicrotask(() => {
      if (!wide() && !drawer()) return;
      const current = nav.querySelector<HTMLElement>('[aria-current="page"], [data-current]');
      (current ?? nav.querySelector<HTMLElement>(".nav-links a, .nav-links button:not([aria-disabled=true])"))?.focus();
    });
  };
  const resize = (): void => {
    const inside = nav.contains(document.activeElement);
    setWide(desktop.matches);
    setDrawer(false);
    if (inside && !desktop.matches) queueMicrotask(() => opener?.focus());
  };
  desktop.addEventListener("change", resize);
  onCleanup(() => desktop.removeEventListener("change", resize));
  onCleanup(registerShortcut({
    id: "nav.focus", key: "[", scope: "global", label: "Focus navigation",
    when: () => props.wanted && !drawer() && !nav.contains(document.activeElement) &&
      !document.querySelector('[aria-modal=true], [role=menu], .is-dragging, .item-panel[data-layout=page]'),
    run: enter,
  }));
  createEffect(on(() => props.route, () => {
    if (drawer() || nav.contains(document.activeElement)) {
      props.inbox?.setOpen(false);
      skip();
    }
  }, { defer: true }));
  createEffect(() => {
    if (props.inbox?.open() || account()?.activity) setDrawer(false);
  });
  const keyboard = (event: KeyboardEvent): void => {
    if (!drawer() || event.defaultPrevented) return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      close();
    } else if (event.key === "Tab") {
      const stops = Array.from(nav.querySelectorAll<HTMLElement>("a[href], button:enabled, input:enabled, select:enabled, textarea:enabled, [tabindex=\"0\"]"))
        .filter((node) => node.tabIndex >= 0 && node.getClientRects().length);
      if (event.target === (event.shiftKey ? stops[0] : stops.at(-1))) {
        event.preventDefault();
        (event.shiftKey ? stops.at(-1) : stops[0])?.focus();
      }
    }
  };
  return (
    <Navigation.Provider value={{
      bind(next, previous) { setAccount((current) => !previous || previous === current ? next : current); },
      opener: () => <Show when={!wide()}><IconButton ref={(node) => { opener = node; }} label="Open navigation" shortcut="["
        icon={BoardsIcon} aria-controls="left-nav" aria-expanded={drawer()} onClick={enter} testid="nav-open" /></Show>,
    }}>
      <div class="shell" style={{ "--nav-width": `${width()}px` }}>
        <div class="nav-slot" hidden={!drawer() && (!wide() || !props.wanted)} role={drawer() ? "dialog" : undefined}
          aria-modal={drawer() || undefined} aria-label={drawer() ? "Navigation" : undefined} onKeyDown={keyboard}
          onClick={(event) => {
            if (event.target === event.currentTarget && drawer()) close();
          }}>
          <nav ref={nav} id="left-nav" class="left-nav" aria-label="Boards and views" data-testid="left-nav"
            onClick={(event) => {
              if (drawer() && event.target instanceof Element && event.target.closest("a")?.hash === location.hash) close();
            }}>
            <div class="nav-head">
              <a class="brand" href="#/" aria-label="Board list" title="All boards"><BoardsIcon />fleet-board</a>
              <Show when={drawer()}><IconButton label="Close navigation" icon={CloseIcon} onClick={close} /></Show>
            </div>
            <div class="nav-links">
              <Show when={props.inbox}>{(inbox) => <InboxButton inbox={inbox()} />}</Show>
              <Show when={props.client.agent}><a class="nav-row" href="#/mine" aria-current={view() === "mine" ? "page" : undefined}>My tasks</a></Show>
              <WaitingEntry waiting={props.waiting} identity={props.identity} manifest={props.client.manifest} current={view() === "waiting"} />
              <a class="nav-row" href="#/unified" aria-current={view() === "unified" ? "page" : undefined}>All tasks</a>
            </div>
            <button type="button" class="nav-skip" onClick={skip}>Skip to content</button>
            <Show when={loaded()}>
              <LeftNav client={props.client} view={props.alias ?? view()} settings={props.route.settings !== null} wide={wide()}
                connection={account()?.connection} reconnecting={props.identity === "reconnecting"}
                width={width()} resize={setWidth} onUnauthorized={props.onUnauthorized} />
            </Show>
            <Show when={props.client.agent}>
              {(agent) => <SignedIn agent={agent()} activity={account()?.activity} toggle={() => account()?.toggle()} />}
            </Show>
            <Show when={account()?.connection}>{(state) => <Connection state={state()} />}</Show>
          </nav>
        </div>
        <div class="nav-content" tabindex="-1" ref={content} inert={drawer()}>{props.children}</div>
      </div>
    </Navigation.Provider>
  );
}
