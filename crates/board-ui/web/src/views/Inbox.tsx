// The signed-in agent's inbox: its state, live from the private stream, and
// the header button with its unread badge. The panel (list, open/read, mark
// all read) is `InboxPanel.tsx`, loaded the first time it opens. One inbox
// per session, shared by the board picker and every board view.
import { createSignal, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { BOARD_ACCESS_ENDED, hostedRpc, reloadOnAccessEnd } from "../accessEnd";
import { EventStream, type ConnectionState } from "../api/sse";
import type { BoardId, InboxEventEnvelope, Rpc } from "../api/types";
import { InboxController } from "../store/inboxController";
import { inboxEventMessage } from "../store/inbox";
import type { PresenceUi } from "./Presence";
import { InboxIcon } from "../ui/icons";
import { Count } from "../ui/Marker";
import type { Favorites } from "../store/favorites";

export interface InboxUi {
  favorites?: Favorites;
  rpc: Rpc;
  onUnauthorized: () => void;
  controller: InboxController;
  /** Read to track any change of the inbox (messages, read state, count, names). */
  tick(): void;
  open: Accessor<boolean>;
  setOpen(open: boolean): void;
  stream: Accessor<ConnectionState>;
  ready: Accessor<boolean>;
  retryBoardCheck: Accessor<(() => void) | undefined>;
  /** Subscribes to the private stream's events (after the inbox applied each); returns the unsubscribe. */
  onEvent(fn: (event: InboxEventEnvelope) => void): () => void;
  /** Subscribes to private stream resets; returns the unsubscribe. */
  onReset(fn: () => void): () => void;
}

/** Starts the session's inbox: first page and count, then the private stream. Disposed with its owner. */
export function createInbox(client: ApiClient, onUnauthorized: () => void, presence: PresenceUi | null = null): InboxUi {
  const shown = hostedRpc === client.rpc ? (client.shownBoards = new Set<BoardId>()) : undefined;
  // Undefined is startup. False suspends views during access check retries.
  const [gate, setGate] = createSignal<boolean | undefined>(client.manifest?.events.includes(BOARD_ACCESS_ENDED) ? undefined : true);
  const ready = () => gate() === true;
  const controller = new InboxController(client.rpc, {
    sent: () => client.sent,
    compareBoards: shown && (async (signal) => {
      if (shown.size) await (await import("./BoardPicker")).compareBoardAccess(client, shown, signal);
    }),
    onGateChange: (open) => setGate((current) => open && current !== false),
  });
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
  const reset = () => {
    for (const fn of [...resetListeners]) {
      try { fn(); } catch { /* A listener cannot interrupt the inbox stream. */ }
    }
    presence?.cache.resync();
    void controller.load().catch(fail);
  };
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
          if (envelope.kind === BOARD_ACCESS_ENDED) {
            if (envelope.seq > controller.store.seq) reloadOnAccessEnd(client.rpc);
            return;
          }
          const topic = hostedRpc === client.rpc && envelope.kind === "message_received" && inboxEventMessage(envelope.data)?.topic;
          if (topic === "member_removed") return reloadOnAccessEnd(client.rpc);
          if (topic === "overflow") {
            controller.store.reset(envelope.cursor);
            reset();
          } else controller.applyEvent(envelope);
          for (const fn of eventListeners) {
            try { fn(envelope); } catch { /* A listener cannot interrupt the inbox stream. */ }
          }
        },
        ...(presence ? presence.handlers : {}),
        connected: () => {
          presence?.handlers.connected();
          client.onStreamConnected?.();
        },
        reset: () => hostedRpc === client.rpc ? reloadOnAccessEnd(client.rpc) : reset(),
        state: setStream,
        unauthorized: onUnauthorized,
      },
    });
    setGate(true);
  });
  void controller.load().catch(fail);
  onCleanup(() => {
    if (shown) client.shownBoards = null;
    inbox.favorites?.dispose();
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
  const retryBoardCheck = () => { if (controller.boardCheckStopped) void controller.load(true).catch(fail); };
  const inbox: InboxUi = {
    rpc: client.rpc, onUnauthorized, controller, tick: () => void tick(), open, setOpen, stream, ready, onEvent, onReset,
    retryBoardCheck: () => (tick(), controller.boardCheckStopped ? retryBoardCheck : undefined),
  };
  return inbox;
}

/** The header button: "Inbox" with the unread count. */
export function InboxButton(props: { inbox: InboxUi }): JSX.Element {
  const unread = (): number => {
    props.inbox.tick();
    return props.inbox.controller.store.unread;
  };
  const label = () => unread() > 0 ? `Inbox, ${unread()} unread` : "Inbox";
  return (
    <button
      type="button"
      class="nav-row inbox-toggle"
      data-testid="inbox-toggle"
      data-unread={unread()}
      data-stream={props.inbox.stream()}
      aria-expanded={props.inbox.open()}
      aria-controls="inbox-panel"
      aria-label={label()}
      title={label()}
      onClick={() => props.inbox.setOpen(!props.inbox.open())}
    >
      <InboxIcon />Inbox
      <Show when={unread() > 0}>
        <Count variant="capsule" tone="info" value={unread()} testid="inbox-badge" />
      </Show>
    </button>
  );
}

export { ago } from "../time";
