// The inbox panel (list, open/read, mark all read): its own chunk, loaded
// the first time the inbox opens (`App.tsx`); the button, its badge and the
// inbox's state stay in the first load (`Inbox.tsx`).
import { createEffect, createMemo, createResource, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import { isApiError } from "../api/client";
import type { Message, MessageSummary, Topic } from "../api/types";
import { PresenceDot, type PresenceUi } from "./Presence";
import { ago } from "../time";
import type { InboxUi } from "./Inbox";
import "./panelStyles";
import "./sidePanelStyles";
import { redactText } from "../safeLinks";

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

function InboxSubject(props: { message: MessageSummary }): JSX.Element {
  const message = props.message;
  // Redact the complete subject before moving text into separate spans.
  const subject = redactText(message.subject || "(no subject)");
  const ref = message.kind === "notification" && message.ref?.item
    ? /^(?:(.+? (?:commented on|mentioned you in (?:a comment on|task|project))) )?([a-z0-9-]+)(#\d+)( .*)?$/.exec(subject)
    : null;
  return (
    <span class="inbox-subject" title={subject}>
      {ref && <span class="inbox-subject-ref"><span>{ref[2]}</span>{ref[3]}</span>}
      <span class="inbox-subject-text">{ref ? (ref[4] ?? "") + (ref[1] ? ` · ${ref[1]}` : "") : subject}</span>
    </span>
  );
}

/** The inbox panel; same placement as the board's instructions panel. */
export function InboxPanel(props: { inbox: InboxUi; presence?: PresenceUi | null }): JSX.Element {
  const controller = props.inbox.controller;
  const store = controller.store;
  const [selected, setSelected] = createSignal<string | null>(null);
  const [now, setNow] = createSignal(Date.now());
  const [busy, setBusy] = createSignal(false);
  const [failure, setFailure] = createSignal<string | null>(null);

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
    return store.list();
  };
  const unread = (): number => {
    props.inbox.tick();
    return store.unread;
  };
  /** The sender as shown: agent-written (a display name), so with no sign-in token. */
  const sender = (message: MessageSummary): string => {
    props.inbox.tick();
    return redactText(controller.senderName(message.sender) ?? message.sender);
  };
  /** The sender's presence dot (agents only, not `system`). */
  const senderDot = (message: MessageSummary): JSX.Element => (
    <Show when={props.presence && message.sender !== "system"}>
      <PresenceDot ui={props.presence ?? null} agent={{ id: message.sender, name: sender(message).replace(/^@/, "") }} />
    </Show>
  );
  const failed = (): boolean => {
    props.inbox.tick();
    return controller.pageFailed;
  };
  // An empty list still offers the control when a page failed: the read
  // history may exist even though nothing has loaded yet.
  const more = (): boolean => {
    props.inbox.tick();
    return controller.hasMore && (store.size > 0 || controller.pageFailed);
  };
  const paging = (): boolean => {
    props.inbox.tick();
    return controller.isPaging;
  };

  const [opened] = createResource(selected, async (id): Promise<Message | null> => {
    setFailure(null);
    try {
      return (await controller.open(id)) ?? null;
    } catch (error) {
      if (!(isApiError(error) && error.code === "forbidden")) setFailure("Could not open this message.");
      return null;
    }
  });

  const markAll = (): void => {
    if (busy()) return;
    setBusy(true);
    setFailure(null);
    controller.markAllRead().then(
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
          <button type="button" class="tool" aria-label="Close inbox" ref={(button) => queueMicrotask(() => { if (!document.querySelector('[aria-modal="true"]')) button.focus(); })} onClick={close}>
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
                            <InboxSubject message={message} />
                          </button>
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
                <Show when={more()}>
                  <button
                    type="button"
                    class="tool inbox-more"
                    data-testid="inbox-more"
                    disabled={paging()}
                    onClick={() => void controller.loadMore()}
                  >
                    {paging() ? "Loading…" : failed() ? "Retry" : "Older messages"}
                  </button>
                </Show>
              </>
            }
          >
            {(id) => <MessageView id={id()} inbox={props.inbox} opened={opened} now={now()} sender={sender} senderDot={senderDot} back={() => setSelected(null)} />}
          </Show>
        </div>
      </aside>
    </Show>
  );
}

function MessageView(props: {
  id: string;
  inbox: InboxUi;
  opened: () => Message | null | undefined;
  now: number;
  sender: (message: MessageSummary) => string;
  senderDot: (message: MessageSummary) => JSX.Element;
  back: () => void;
}): JSX.Element {
  const controller = props.inbox.controller;
  const summary = (): MessageSummary | undefined => {
    props.inbox.tick();
    return controller.message(props.id) ?? controller.store.get(props.id);
  };
  const full = (): Message | undefined => {
    props.inbox.tick();
    props.opened();
    return controller.message(props.id);
  };
  const subject = createMemo(() => redactText(summary()?.subject || "(no subject)"));
  const subjectMayBeCapped = (): boolean => {
    const message = summary();
    const raw = message?.subject ?? "";
    // The daemon caps generated subjects at 200 characters.
    return message?.kind === "notification" && [...raw].length === 200 && !subject().endsWith("…");
  };
  const [link] = createResource(
    () => full()?.ref ?? summary()?.ref,
    (ref) => controller.refLink(ref),
  );
  return (
    <article class="inbox-message" data-testid="inbox-message" data-id={props.id}>
      <Button variant="secondary" size="sm" testid="inbox-back" onClick={() => props.back()}>
        ← All messages
      </Button>
      <Show when={summary()} fallback={<p class="muted">This message is no longer in the inbox.</p>}>
        {(message) => (
          <>
            <h3 class="inbox-message-subject" title={subject()}>{subject()}{subjectMayBeCapped() ? "…" : ""}</h3>
            <p class="inbox-meta muted">
              {props.senderDot(message())}
              <span class="inbox-from">{props.sender(message())}</span> · {topicName(message())} ·{" "}
              <time dateTime={new Date(message().created_at).toISOString()}>{ago(message().created_at, props.now)}</time>
            </p>
            <Show when={link()}>
              {(target) => (
                <p class="inbox-ref">
                  <a href={target().href} data-testid="inbox-ref">
                    {/* A mention in a comment opens its item's panel, where the comment is. */}
                    Open {redactText(message().topic === "mentioned" && (full()?.ref ?? summary()?.ref)?.comment ? `the comment on ${target().label}` : target().label)}
                  </a>
                </p>
              )}
            </Show>
            <Show when={full()} fallback={<p class="muted">Loading…</p>}>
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
