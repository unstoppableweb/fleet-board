// "Waiting on me" (manifest feature `item.waiting`): the header entry with
// a count and its panel listing, across every board, the items whose
// question waits on the signed-in agent. One feed per session, shared by the
// board picker and every board view; it reads again on a `waiting_on` notice
// from the private inbox stream and on an open board's events that change a
// wait (`store/waiting.ts`). Questions are agent-written: text, never HTML.
// The item panel's "Waiting on" section is `WaitingSection.tsx`.
import { createSignal, onCleanup, Show, type JSX } from "solid-js";
import { hostedRpc } from "../accessEnd";
import { isApiError, type ApiClient } from "../api/client";
import { WAITING_FEATURE, type EventEnvelope, type Manifest } from "../api/types";
import { waitingEntry, type Identity } from "../session";
import { hasFindItems } from "../features";
import { countText, WaitingFeed } from "../store/waiting";
import type { InboxUi } from "./Inbox";
import { lazyPanel } from "./lazy";
import { navigationMenu } from "../ui/dismiss";
import { NavTriangle, WaitingIcon } from "../ui/icons";
import { Count } from "../ui/Marker";

export function hasWaiting(manifest: Manifest | null): boolean {
  return manifest?.features.includes(WAITING_FEATURE) ?? false;
}

export interface WaitingUi {
  feed: WaitingFeed;
  client: ApiClient;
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
  if (!hasWaiting(client.manifest) || !hasFindItems(client.manifest) || self === undefined) return null;
  const [tick, setTick] = createSignal(0, { equals: false });
  const feed = new WaitingFeed(client.rpc, self, () => {
    if (isApiError(feed.error) && feed.error.code === "unauthorized") onUnauthorized();
    setTick(0);
  }, client);
  // Notices, and snapshot recoveries (which replay no notices).
  if (inbox) {
    onCleanup(inbox.onEvent((event) => feed.applyInboxEvent(event)));
    onCleanup(inbox.controller.onReloaded(() => void feed.load()));
    onCleanup(inbox.onReset(() => feed.reset()));
  }
  if (!inbox || inbox.ready() || client.rpc === hostedRpc) void feed.load();
  onCleanup(() => feed.dispose());
  const ordered = waitingEntry("signed-in", client.manifest?.features ?? null, true) === "live";
  return { feed, client, ordered, tick, applyBoardEvent: (event) => feed.applyBoardEvent(event) };
}

/** The dropdown's list (`WaitingList.tsx`), loaded the first time it opens; the count stays here. */
const WaitingList = lazyPanel(() => import("./WaitingList").then((m) => m.default), "what waits on you");

/**
 * The rail's "Waiting on me": the live entry when signed in, else a
 * disabled one saying why (`waitingEntry`); nothing without `item.waiting`.
 */
export function WaitingEntry(props: { current?: boolean; waiting: WaitingUi | null | undefined; identity: Identity; manifest: Manifest | null }): JSX.Element {
  const { waiting, identity, manifest } = props;
  if (!waiting) {
    if (waitingEntry(identity, manifest?.features ?? null) !== "disabled") return null;
    const why = identity === "reconnecting" ? "Reconnecting…" : "Sign in to see what waits on you.";
    return <button type="button" class="nav-row waiting-toggle" data-testid="waiting-toggle" aria-disabled="true" title={why} aria-label={`Waiting on me. ${why}`}>
      <WaitingIcon />Waiting on me
    </button>;
  }
  const menu = navigationMenu(() => void waiting.feed.load());
  const feed = (): WaitingFeed => {
    waiting.tick();
    return waiting.feed;
  };
  const hosted = waiting.client.rpc === hostedRpc;
  const count = (): string => countText(feed());
  const failed = (): boolean => hosted && feed().error !== null;
  const name = (): string => failed() ? "Waiting on me, could not load" : count() ? `Waiting on me, ${count()}` : "Waiting on me";
  const label = () => <><WaitingIcon />Waiting on me</>;
  const badge = () => (
    <Show when={count() && !failed()} fallback={failed() && <span class="muted">Error</span>}>
      <Count variant="capsule" value={feed().items.length} partial={feed().more} testid="waiting-count" />
    </Show>
  );
  return (
    <div class="waiting" ref={menu.ref} onKeyDown={menu.keydown}>
      {waiting.ordered && (
        <a class="nav-row waiting-link" href="#/waiting" aria-current={props.current ? "page" : undefined} data-testid="waiting-link" aria-label={name()} title={name()}>
          {label()}{badge()}
        </a>
      )}
      <button
        type="button"
        class="nav-row waiting-toggle"
        data-testid="waiting-toggle"
        data-count={count()}
        aria-expanded={menu.open()}
        aria-controls="waiting-panel"
        aria-label={`Quick view: ${name()}`}
        title={`Quick view: ${name()}`}
        onClick={menu.toggle}
      >
        {!waiting.ordered && label()}
        <NavTriangle />
        {!waiting.ordered && badge()}
      </button>
      <Show when={menu.open()}>
        <div
          class="settings-menu waiting-menu"
          id="waiting-panel"
          role="dialog"
          aria-label="Waiting on me"
          data-testid="waiting-panel"
        >
          <WaitingList waiting={waiting} close={menu.close} />
        </div>
      </Show>
    </div>
  );
}
