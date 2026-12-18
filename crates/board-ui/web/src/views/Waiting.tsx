// "Waiting on me" (manifest feature `item.waiting`): the header entry with
// a count and its panel listing, across every board, the items whose
// question waits on the signed-in agent. One feed per session, shared by the
// board picker and every board view; it reads again on a `waiting_on` notice
// from the private inbox stream and on an open board's events that change a
// wait (`store/waiting.ts`). Questions are agent-written: text, never HTML.
// The item panel's "Waiting on" section is `WaitingSection.tsx`.
import { createEffect, createSignal, onCleanup, Show, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { WAITING_FEATURE, type EventEnvelope, type Manifest } from "../api/types";
import { waitingEntry, type Identity } from "../session";
import { connectInbox, countText, WaitingFeed } from "../store/waiting";
import { ago, type InboxUi } from "./Inbox";
import { lazyPanel } from "./lazy";
import { dismissOutside } from "../ui/dismiss";
import { ChevronDownIcon, WaitingIcon } from "../ui/icons";
import { Count } from "../ui/Marker";

export function hasWaiting(manifest: Manifest | null): boolean {
  return manifest?.features.includes(WAITING_FEATURE) ?? false;
}

export interface WaitingUi {
  feed: WaitingFeed;
  /** Whether the daemon can page the full view in wait order. */
  ordered: boolean;
  /** Read to track any change of the list. */
  tick(): void;
  /** An open board's stream event. */
  applyBoardEvent(event: EventEnvelope): void;
}

/** Starts the session's "Waiting on me" feed (null without the feature or a signed-in agent). */
export function createWaiting(client: ApiClient, inbox: InboxUi | null, onUnauthorized: () => void): WaitingUi | null {
  const self = client.agent?.id;
  if (!hasWaiting(client.manifest) || self === undefined) return null;
  const feed = new WaitingFeed(client.rpc, self);
  const [tick, setTick] = createSignal(0, { equals: false });
  const offFeed = feed.subscribe(() => {
    if (isApiError(feed.error) && feed.error.code === "unauthorized") onUnauthorized();
    setTick(0);
  });
  // Notices, and snapshot recoveries (which replay no notices).
  const offInbox = inbox ? connectInbox(feed, { onEvent: inbox.onEvent, onReloaded: (fn) => inbox.controller.onReloaded(() => fn()) }) : undefined;
  void feed.load();
  onCleanup(() => {
    offFeed();
    offInbox?.();
    feed.dispose();
  });
  const ordered = waitingEntry("signed-in", client.manifest?.features ?? null, true) === "live";
  return { feed, ordered, tick: () => void tick(), applyBoardEvent: (event) => feed.applyBoardEvent(event) };
}

/** The dropdown's list (`WaitingList.tsx`), loaded the first time it opens; the count stays here. */
const WaitingList = lazyPanel(() => import("./WaitingList").then((m) => m.default), "what waits on you");

/**
 * The header's "Waiting on me": the live entry when signed in, else a
 * disabled one saying why (`waitingEntry`); nothing without `item.waiting`.
 */
export function WaitingEntry(props: { current?: boolean; waiting: WaitingUi | null | undefined; identity: Identity; manifest: Manifest | null }): JSX.Element {
  const why = (): string => (props.identity === "reconnecting" ? "Reconnecting: what waits on you shows once the daemon answers." : "Sign in to see what waits on you.");
  return (
    <Show
      when={props.waiting}
      fallback={
        <Show when={waitingEntry(props.identity, props.manifest?.features ?? null) === "disabled"}>
          <button type="button" class="tool waiting-toggle" data-testid="waiting-toggle" aria-disabled="true" title={why()} aria-label={`Waiting on me. ${why()}`}>
            <span class="topbar-icon" aria-hidden="true">
              <WaitingIcon />
            </span>
            <span class="topbar-label">Waiting on me</span>
          </button>
        </Show>
      }
    >
      {(waiting) => <WaitingButton waiting={waiting()} current={props.current} />}
    </Show>
  );
}

/**
 * The header entry, a split control: "Waiting on me N" opens the view
 * (`#/waiting`), and the chevron beside it (`waiting-toggle`) the quick view,
 * a dropdown with the list.
 */
export function WaitingButton(props: { waiting: WaitingUi; current?: boolean }): JSX.Element {
  const [open, setOpen] = createSignal(false);
  const [now, setNow] = createSignal(Date.now());
  let root: HTMLDivElement | undefined;
  const feed = (): WaitingFeed => {
    props.waiting.tick();
    return props.waiting.feed;
  };
  const count = (): string => countText(feed());
  const name = (): string => (count() === "" ? "Waiting on me" : `Waiting on me, ${count()}`);
  const label = () => (
    <>
        <span class="topbar-icon" aria-hidden="true">
          <WaitingIcon />
        </span>
        <span class="topbar-label">Waiting on me</span>
        <Show when={feed().items.length > 0}>
          <Count variant="capsule" tone="neutral" value={feed().items.length} partial={feed().more} testid="waiting-count" />
        </Show>
    </>
  );
  createEffect(() => {
    if (!open()) return;
    setNow(Date.now());
    dismissOutside(root, () => setOpen(false));
  });
  return (
    <div class="settings waiting" ref={root} onKeyDown={(event) => {
        if (event.key === "Escape" && open()) {
          event.preventDefault();
          event.stopPropagation();
          setOpen(false);
          root?.querySelector("button")?.focus();
        }
      }}>
      <Show when={props.waiting.ordered}>
        <a class="tool waiting-link" href="#/waiting" aria-current={props.current ? "page" : undefined} data-testid="waiting-link" aria-label={name()} title={name()}>
          {label()}
        </a>
      </Show>
      <button
        type="button"
        class="tool waiting-toggle"
        data-testid="waiting-toggle"
        data-count={count()}
        aria-expanded={open()}
        aria-controls="waiting-panel"
        aria-label={`Quick view: ${name()}`}
        title={`Quick view: ${name()}`}
        onClick={() => {
          const next = !open();
          // Opening reads the list again, in case a notice never arrived.
          if (next) props.waiting.feed.panelOpened();
          setOpen(next);
        }}
      >
        <Show when={!props.waiting.ordered}>{label()}</Show>
        <ChevronDownIcon />
      </button>
      <Show when={open()}>
        <div
          class="settings-menu waiting-menu"
          id="waiting-panel"
          role="dialog"
          aria-label="Waiting on me"
          data-testid="waiting-panel"
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              setOpen(false);
              root?.querySelector("button")?.focus();
            }
          }}
        >
          <WaitingList waiting={props.waiting} now={now} close={() => setOpen(false)} />
        </div>
      </Show>
    </div>
  );
}
