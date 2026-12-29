// The inbox panel (list, open/read, mark all read): its own chunk, loaded
// the first time the inbox opens (`App.tsx`); the button, its badge and the
// inbox's state stay in the first load (`Inbox.tsx`).
import { boardMark } from "./BoardMark";
import { useBoardInventory } from "./BoardPicker";
import { createEffect, createMemo, createResource, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import type { BoardSummary, Message, MessageSummary, Topic } from "../api/types";
import { inboxDetails } from "../store/inboxDetails";
import { inboxList } from "../store/inboxList";
import { PresenceDot, type PresenceUi } from "./Presence";
import { ago } from "../time";
import type { InboxUi } from "./Inbox";
import "./panelStyles";
import "./sidePanelStyles";
import { redactText } from "../safeLinks";
import { inboxHeading, inboxSubject } from "./inboxSubject";

const TOPIC: Record<Topic, string> = {
  comment: "Comment",
  status: "Status",
  owner: "Owner",
  subscribe: "Subscribed",
  board_joined: "Joined",
  instructions_changed: "Instructions",
  deps_cleared: "Unblocked",
  waiting_on: "Waiting",
  overflow: "Overflow",
  mentioned: "Mentioned",
  duplicate: "Duplicate",
  board: "Moved",
  member_removed: "Member removed",
  unknown: "Notice",
};

function topicName(message: MessageSummary): string {
  if (message.topic) return TOPIC[message.topic] ?? TOPIC.unknown;
  return message.kind === "direct" ? "Message" : TOPIC.unknown;
}

function InboxSubject(props: { message: MessageSummary; activeBoard?: string; board?: BoardSummary | null }): JSX.Element {
  const split = createMemo(() => inboxSubject(props.message));
  return (
    <span class="inbox-subject" title={split().ref && split().ref?.slug !== props.activeBoard && props.board === null ? split().text : split().subject}>
      <Show when={split().ref}>{(ref) =>
        <span class="inbox-subject-ref">
          <Show when={ref().slug !== props.activeBoard && props.board !== null}>{props.board && boardMark(props.board)}<span>{ref().slug}</span></Show>
          {ref().number}
        </span>
      }</Show>
      <span class="inbox-subject-text">{split().text}</span>
    </span>
  );
}

/** The inbox panel; same placement as the board's instructions panel. */
export function InboxPanel(props: { inbox: InboxUi; presence?: PresenceUi | null; activeBoard?: string }): JSX.Element {
  const controller = props.inbox.controller;
  const board = useBoardInventory();
  const list = inboxList(controller);
  const { senderName, markAllRead, deniedBoards } = inboxDetails(controller);
  const store = controller.store;
  const [selected, setSelected] = createSignal<string | null>(null);
  const [now, setNow] = createSignal(Date.now());
  const [busy, setBusy] = createSignal(false);
  const [failure, setFailure] = createSignal<string | null>(null);

  if (props.inbox.open()) list.activate();
  createEffect(() => {
    if (!props.inbox.open()) return;
    list.activate();
    onCleanup(() => list.deactivate());
  });

  // Relative times move on while the panel is open.
  createEffect(() => {
    if (!props.inbox.open()) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 30_000);
    onCleanup(() => clearInterval(timer));
  });
  // A closed panel reopens on the list.
  createEffect(() => {
    if (!props.inbox.open()) setSelected(null);
  });

  const messages = (): readonly MessageSummary[] => {
    props.inbox.tick();
    return list.list();
  };
  const unread = (): number => {
    props.inbox.tick();
    return store.unread;
  };
  /** The sender as shown: agent-written (a display name), so with no sign-in token. */
  const sender = (message: MessageSummary): string => {
    props.inbox.tick();
    return redactText(senderName(message.sender) ?? message.sender);
  };
  /** The sender's presence dot (agents only, not `system`). */
  const senderDot = (message: MessageSummary): JSX.Element => (
    <Show when={props.presence && message.sender !== "system"}>
      <PresenceDot ui={props.presence ?? null} agent={{ id: message.sender, name: sender(message).replace(/^@/, "") }} />
    </Show>
  );
  const failed = (): boolean => {
    props.inbox.tick();
    return list.pageFailed;
  };
  // An empty list still offers the control when a page failed: the read
  // history may exist even though nothing has loaded yet.
  const more = (): boolean => {
    props.inbox.tick();
    return list.hasMore && (list.size > 0 || list.pageFailed);
  };
  const paging = (): boolean => {
    props.inbox.tick();
    return list.isPaging;
  };

  let closeButton: HTMLButtonElement | undefined;
  const markAll = (): void => {
    if (busy()) return;
    setBusy(true);
    setFailure(null);
    closeButton?.focus();
    markAllRead().then(
      () => setBusy(false),
      () => {
        setBusy(false);
        setFailure("Could not mark the inbox read.");
      },
    );
  };

  const close = (): void => {
    props.inbox.setOpen(false);
    document.querySelector<HTMLElement>('[data-testid="nav-open"], .nav-slot:not([hidden]) .inbox-toggle')?.focus();
  };
  return (
    <Show when={props.inbox.open()}>
      <aside class="panel inbox-panel" id="inbox-panel" data-testid="inbox-panel" aria-labelledby="inbox-title" onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          close();
        }
      }}>
        <header class="panel-head">
          <h2 id="inbox-title">Inbox</h2>
          <span class="muted" data-testid="inbox-unread">
            {unread()} unread
          </span>
          <span class="spacer" />
          <Button variant="secondary" size="sm" testid="inbox-mark-all" disabled={busy() || unread() === 0} onClick={markAll}>
            Mark all read
          </Button>
          <button type="button" class="tool" aria-label="Close inbox" ref={(button) => { closeButton = button; queueMicrotask(() => { if (!document.querySelector('[aria-modal="true"]')) button.focus(); }); }} onClick={close}>
            Close
          </button>
        </header>
        <Show when={failure()}>
          {(text) => (
            <p class="notice error inbox-failure" role="alert">
              {text()}
            </p>
          )}
        </Show>
        <div class="panel-body inbox-body">
          <Show
            keyed
            when={selected()}
            fallback={
              <>
                <Show when={messages().length > 0} fallback={
                    <p class="muted" data-testid="inbox-empty">
                      {failed() ? "Messages could not be loaded." : paging() ? "Loading…" : "No messages."}
                    </p>
                  }>
                  <ul class="inbox-list" data-testid="inbox-list">
                    <For each={messages()}>
                      {(message) => (
                        <li>
                          <button
                            type="button"
                            class="inbox-item"
                            data-testid="inbox-item"
                            data-id={message.id}
                            data-unread={message.read_at === undefined ? "true" : "false"}
                            data-topic={message.topic ?? message.kind}
                            onClick={() => setSelected(message.id)}
                          >
                            <span class="inbox-line">
                              <span class="inbox-dot ui-dot" data-tone="info" role="img" aria-label="Unread" />
                              {senderDot(message)}
                              <span class="inbox-from">{sender(message)}</span>
                              <span class="inbox-topic">{topicName(message)}</span>
                              <span class="spacer" />
                              <time class="inbox-time" dateTime={new Date(message.created_at).toISOString()}>
                                {ago(message.created_at, now())}
                              </time>
                            </span>
                            <InboxSubject message={message} activeBoard={props.activeBoard} board={deniedBoards.has(message.ref?.board ?? "") ? null : board().get(message.ref?.board ?? "")} />
                          </button>
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
                <Show when={messages().length > 0 && failed()}>
                  <p class="notice error inbox-failure" role="alert" data-testid="inbox-page-error">
                    Messages could not be loaded.
                  </p>
                </Show>
                <Show when={more()}>
                  <button
                    type="button"
                    class="tool inbox-more"
                    data-testid="inbox-more"
                    disabled={paging()}
                    onClick={() => void list.loadMore()}
                  >
                    {paging() ? "Loading…" : failed() ? "Retry" : "Older messages"}
                  </button>
                </Show>
              </>
            }
          >
            {(id) => <MessageView id={id} inbox={props.inbox} now={now()} sender={sender} senderDot={senderDot} back={() => setSelected(null)} />}
          </Show>
        </div>
      </aside>
    </Show>
  );
}

function MessageView(props: {
  id: string;
  inbox: InboxUi;
  now: number;
  sender: (message: MessageSummary) => string;
  senderDot: (message: MessageSummary) => JSX.Element;
  back: () => void;
}): JSX.Element {
  const controller = props.inbox.controller;
  const list = inboxList(controller);
  const details = inboxDetails(controller);
  const accessEpoch = createMemo(() => {
    props.inbox.tick();
    return controller.accessEpoch;
  });
  const [opened, { refetch }] = createResource(accessEpoch, async (epoch) => {
    try {
      return await details.open(props.id) ? epoch : false;
    } catch {
      return false;
    }
  });
  const full = (): Message | undefined => {
    props.inbox.tick();
    return details.message(props.id);
  };
  const summary = () => full() ?? list.get(props.id);
  const request = new AbortController();
  onCleanup(() => request.abort());
  const ref = createMemo(() => !opened.loading && opened() === accessEpoch() ? full()?.ref : undefined);
  const linkSource = createMemo(() => {
    const value = ref();
    return value && { ref: value, epoch: accessEpoch() };
  });
  const [link] = createResource(linkSource, async (source) => ({
    source,
    target: await details.refLink(source.ref, request.signal),
  }));
  const target = () => {
    const source = linkSource();
    if (!source || source.epoch !== accessEpoch() || link.state !== "ready") return;
    const resolved = link();
    if (resolved.source === source) return resolved.target;
  };
  const heading = createMemo(() => {
    const message = summary();
    return message && inboxHeading(message, target()?.title);
  });
  return (
    <article class="inbox-message" data-testid="inbox-message" data-id={props.id}>
      <Button variant="secondary" size="sm" testid="inbox-back" onClick={() => props.back()}>
        ← All messages
      </Button>
      <Show when={summary()} fallback={<p class="muted">This message is no longer in the inbox.</p>}>
        {(message) => (
          <>
            <h3 class="inbox-message-subject" title={heading()?.subject}>{heading()?.subject}</h3>
            <Show when={heading()?.itemTitle}>
              {(title) => <p class="inbox-item-title">{title()}</p>}
            </Show>
            <p class="inbox-meta muted">
              {props.senderDot(message())}
              <span class="inbox-from">{props.sender(message())}</span> · {topicName(message())} ·{" "}
              <time dateTime={new Date(message().created_at).toISOString()}>{ago(message().created_at, props.now)}</time>
            </p>
            <Show when={target()}>
              {(target) => (
                <p class="inbox-ref">
                  <a href={target().href} data-testid="inbox-ref">
                    {/* A mention in a comment opens its item's panel, where the comment is. */}
                    Open {redactText(message().topic === "mentioned" && ref()?.comment ? `the comment on ${target().label}` : target().label)}
                  </a>
                </p>
              )}
            </Show>
            <Show when={opened.latest === false}>
              <p class="notice error" role="alert">{full() ? "Could not refresh this message." : "Could not open this message."}</p>
              <Button size="sm" busy={opened.loading} onClick={() => void refetch()}>Retry</Button>
            </Show>
            <Show when={full()} fallback={
              <Show when={opened.loading && opened.latest !== false}><p class="muted" role="status">Loading…</p></Show>
            }>
              {(whole) => (
                <>
                  {/* Written by another agent: untrusted, shown as text, never as HTML, and a
                      sign-in link to this daemon shows no token. */}
                  <div class="message-body" data-testid="message-body">
                    {redactText(whole().body)}
                  </div>
                  <Show when={whole().instructions !== undefined}>
                    <h4 class="inbox-instructions-head">
                      Instructions
                      <Show when={whole().ref?.instruction_version}>{(version) => <span class="version"> v{version()}</span>}</Show>
                    </h4>
                    <div class="instructions-text message-instructions" data-testid="message-instructions">
                      {redactText(whole().instructions ?? "")}
                    </div>
                  </Show>
                </>
              )}
            </Show>
          </>
        )}
      </Show>
    </article>
  );
}
