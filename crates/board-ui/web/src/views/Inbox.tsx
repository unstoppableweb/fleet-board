// The signed-in agent's inbox: its state, live from the private stream, and
// the header button with its unread badge. The panel (list, open/read, mark
// all read) is `InboxPanel.tsx`, loaded the first time it opens. One inbox
// per session, shared by the board picker and every board view.
import { createSignal, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { EventStream, type ConnectionState } from "../api/sse";
import type { InboxEventEnvelope } from "../api/types";
import { InboxController } from "../store/inboxController";
import type { PresenceUi } from "./Presence";
import { InboxIcon } from "../ui/icons";

export interface InboxUi {
  controller: InboxController;
  /** Read to track any change of the inbox (messages, read state, count, names). */
  tick(): void;
  open: Accessor<boolean>;
  setOpen(open: boolean): void;
  stream: Accessor<ConnectionState>;
  /** Subscribes to the private stream's events (after the inbox applied each); returns the unsubscribe. */
  onEvent(fn: (event: InboxEventEnvelope) => void): () => void;
  /** Subscribes to private stream resets; returns the unsubscribe. */
  onReset(fn: () => void): () => void;
}

/** Starts the session's inbox: first page and count, then the private stream. Disposed with its owner. */
export function createInbox(client: ApiClient, onUnauthorized: () => void, presence: PresenceUi | null = null): InboxUi {
  const controller = new InboxController(client.rpc, { sent: () => client.sent });
  const [tick, setTick] = createSignal(0, { equals: false });
  const [open, setOpen] = createSignal(false);
  const [stream, setStream] = createSignal<ConnectionState>("connecting");
  const unsubscribe = controller.store.subscribe(() => setTick(0));
  client.onUnread = (count, request) => controller.unreadFromHeader(count, request);
  const fail = (error: unknown): void => {
    if (isApiError(error) && error.code === "unauthorized") onUnauthorized();
  };
  const eventListeners = new Set<(event: InboxEventEnvelope) => void>();
  const resetListeners = new Set<() => void>();
  let events: EventStream<InboxEventEnvelope> | null = null;
  const offReloaded = controller.onReloaded((cursor) => {
    events?.close();
    events = new EventStream<InboxEventEnvelope>({
      token: client.token,
      path: "/api/v1/inbox/events",
      after: cursor,
      poll: (after, limit, signal) => client.rpc("inbox_after", { after, limit }, signal),
      // The session's presence source: frames are global, so one stream is enough.
      presence: presence !== null,
      handlers: {
        event: (envelope) => {
          controller.applyEvent(envelope);
          for (const fn of eventListeners) {
            try { fn(envelope); } catch { /* A listener cannot interrupt the inbox stream. */ }
          }
        },
        ...(presence ? presence.handlers : {}),
        connected: () => {
          presence?.handlers.connected();
          client.onStreamConnected?.();
        },
        reset: () => {
          for (const fn of resetListeners) {
            try { fn(); } catch { /* A listener cannot interrupt the inbox stream. */ }
          }
          presence?.cache.resync();
          void controller.load().catch(fail);
        },
        state: setStream,
        unauthorized: onUnauthorized,
      },
    });
  });
  void controller.load().catch(fail);
  onCleanup(() => {
    offReloaded();
    unsubscribe();
    events?.close();
    controller.dispose();
    if (client.onUnread) client.onUnread = null;
  });
  const onEvent = (fn: (event: InboxEventEnvelope) => void): (() => void) => {
    eventListeners.add(fn);
    return () => eventListeners.delete(fn);
  };
  const onReset = (fn: () => void): (() => void) => {
    resetListeners.add(fn);
    return () => resetListeners.delete(fn);
  };
  return { controller, tick: () => void tick(), open, setOpen, stream, onEvent, onReset };
}

function badgeText(count: number): string {
  return count > 999 ? "999+" : String(count);
}

/** The header button: "Inbox" with the unread count. */
export function InboxButton(props: { inbox: InboxUi }): JSX.Element {
  const unread = (): number => {
    props.inbox.tick();
    return props.inbox.controller.store.unread;
  };
  return (
    <button
      type="button"
      class="tool inbox-toggle"
      data-testid="inbox-toggle"
      data-unread={unread()}
      data-stream={props.inbox.stream()}
      aria-expanded={props.inbox.open()}
      aria-controls="inbox-panel"
      aria-label={unread() > 0 ? `Inbox, ${unread()} unread` : "Inbox"}
      title={unread() > 0 ? `Inbox, ${unread()} unread` : "Inbox"}
      onClick={() => props.inbox.setOpen(!props.inbox.open())}
    >
      <span class="topbar-icon" aria-hidden="true">
        <InboxIcon />
      </span>
      <span class="topbar-label">Inbox</span>
      <Show when={unread() > 0}>
        <span class="badge" data-testid="inbox-badge">
          {badgeText(unread())}
        </span>
      </Show>
    </button>
  );
}

export { ago } from "../time";
