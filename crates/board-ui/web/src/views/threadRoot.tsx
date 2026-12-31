// A comment thread's place in the feed (manifest
// feature `comment.threads`), in the item panel's chunk. Most roots have no
// replies, so a root shows as a light row: the flat comment, with "Reply" and
// "Resolve thread" in its meta row. The full thread card (`Threads.tsx`, the
// replies, the collapse, the resolved line and the composer) is a lazy chunk
// of its own, loaded only when a thread needs it: it has replies or a
// resolution, a reply is sending, or the viewer opens its composer ("Reply",
// `R`). Until it loads, or if it can't, the light row stays. The thread store
// and the event handling are the panel's (`store/threads.ts`), so live
// updates by seq apply while the chunk is not loaded.
import { children, createEffect, createMemo, createSignal, on, onCleanup, Show, untrack, type Accessor, type JSX } from "solid-js";
import { newIdempotencyKey } from "../api/client";
import type { Agent, AgentRef, Comment } from "../api/types";
import { DraftKey } from "../draftKey";
import { notifyDraftsChanged, registerDraft } from "../navGuard";
import { redactText } from "../safeLinks";
import type { ItemController } from "../store/itemController";
import { ago } from "../time";
import { Button } from "../ui/Button";
import { ActorTag } from "./ActorTag";
import type { AttachmentsEnv } from "./Attachments";
import type { MentionNamer } from "./Markdown";
import type { MentionDirectory } from "./MentionField";
import { PresenceDot, type PresenceUi } from "./Presence";
import type { ThreadCard as Card } from "./Threads";
import "../styles/thread-root.css";

/** The shortcut that replies to the focused comment's thread (Linear's `R`). */
export const REPLY_KEY = "r";

export type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

/**
 * One thread's view state, kept for the page's life (`keptThreadUi`): a feed
 * entry can be rebuilt (its comment read again from its event), and a task
 * switch or a panel close must never take a draft with it.
 */
/** A file a reply's upload owes, with the idempotency key of its first upload. */
export interface OwedFile {
  file: File;
  key: string;
}

export interface ThreadUi {
  draft: Accessor<string>;
  setDraft: (text: string) => void;
  files: Accessor<File[]>;
  setFiles: (files: File[]) => void;
  composing: Accessor<boolean>;
  setComposing: (open: boolean) => void;
  /** All replies shown (the "N more replies" control was used). */
  expanded: Accessor<boolean>;
  setExpanded: (open: boolean) => void;
  /** A resolved thread shown whole instead of as its line. */
  opened: Accessor<boolean>;
  setOpened: (open: boolean) => void;
  keys: DraftKey;
  /**
   * A reply to this thread is in flight. No new draft starts until its write
   * settles (one reply at a time, as the comment box posts one comment at a
   * time), so a refused reply always gets its text and files back, and its
   * retry its own idempotency key.
   */
  sending: Accessor<boolean>;
  setSending: (value: boolean) => void;
  /**
   * Files of a posted reply that did not land before its panel closed (not sent, cut off, or refused
   * before the close): the thread's next panel attaches them to that reply (`Threads.tsx`), so a close
   * never loses them. Each keeps the idempotency key of its first upload, so a send again of a file
   * whose cut-off upload still commits replays that upload: the reply never holds it twice.
   */
  owed: { reply: string; board: string; files: OwedFile[]; busy?: boolean }[];
  pendingFiles?: number;
  discardGen?: number;
  /** Focus moves into the composer once it renders. */
  focusComposer: boolean;
  /** The thread has shown its card: it stays a card, so a closing composer or a sent reply never swaps it back. */
  carded: boolean;
}

function threadUi(): ThreadUi {
  const [draft, setDraft] = createSignal("");
  const [files, setFiles] = createSignal<File[]>([]);
  const [composing, setComposing] = createSignal(false);
  const [expanded, setExpanded] = createSignal(false);
  const [opened, setOpened] = createSignal(false);
  const [sending, setSending] = createSignal(false);
  return { draft, setDraft, files, setFiles, composing, setComposing, expanded, setExpanded, opened, setOpened, keys: new DraftKey(), sending, setSending, owed: [], focusComposer: false, carded: false };
}

const keptUis = new Map<string, ThreadUi>();
/** A thread holds a draft: text, files, a reply in flight or a posted reply's files still owed. */
const holds = (ui: ThreadUi): boolean => ui.sending() || ui.draft().trim() !== "" || ui.files().length > 0 || ui.owed.length > 0;
// Nothing is lost on a move or a session switch, so nothing asks there, as for the structured answers
// (`questions.ts`); a reload or closing the tab warns while any thread holds a draft.
registerDraft("a reply", () => [...keptUis.values()].some(holds), "unload");

/**
 * A thread's view state for a new panel, kept for the page's life by `key`
 * (account, store, item and root), as `waitingState.ts` keeps the waiting
 * reply: its reply draft, files, unsettled key (a retry reuses it) and open
 * composer come back when its task opens again, and a reply in flight
 * settles into it after the panel closed. Another thread, item, store or
 * identity never sees it.
 */
export function keptThreadUi(key: string): ThreadUi {
  let ui = keptUis.get(key);
  if (ui === undefined) keptUis.set(key, (ui = threadUi()));
  // The new panel's own: the card is decided again, and no focus moves (a kept draft keeps its open
  // composer and expansion).
  ui.carded = ui.focusComposer = false;
  return ui;
}

export function trackFiles(ui: ThreadUi): (end?: boolean) => boolean {
  const gen = ui.discardGen ?? 0;
  ui.pendingFiles = (ui.pendingFiles ?? 0) + 1;
  return (end) => {
    const ok = (ui.discardGen ?? 0) === gen;
    if (end && ok && ui.pendingFiles && !--ui.pendingFiles) notifyDraftsChanged();
    return ok;
  };
}

export function itemOwed(prefix: string, drop?: boolean): boolean {
  let any = false;
  for (const [key, ui] of keptUis) {
    if (!key.startsWith(prefix) || (!ui.owed.length && !ui.pendingFiles)) continue;
    if (!drop) return true;
    any = true;
    ui.discardGen = (ui.discardGen ?? 0) + 1;
    ui.pendingFiles = 0;
    for (const owed of ui.owed.splice(0)) owed.files = [];
  }
  if (any) notifyDraftsChanged();
  return any;
}

/** A panel closed: its threads that hold a draft stay kept, the others are forgotten. */
export function releaseThreadUis(uis: Map<string, ThreadUi>): void {
  for (const [key, ui] of uis) {
    if (holds(ui)) keptUis.set(key, ui);
    else if (keptUis.get(key) === ui) keptUis.delete(key);
  }
}

/** Opens a thread's composer and moves the focus into it once it renders (loading the card first); not while a reply is in flight. */
export function openComposer(ui: ThreadUi): void {
  if (ui.sending()) return;
  ui.focusComposer = true;
  ui.setComposing(true);
}

export interface ThreadEnv {
  controller: ItemController;
  /** Read to track the item store. */
  track: () => void;
  write: Write;
  now: Accessor<number>;
  frozen: () => boolean;
  /** Thread writes require board membership. */
  mayWrite: () => boolean;
  presence: PresenceUi | null;
  directory: MentionDirectory | undefined;
  waitingOn: () => string[] | undefined;
  attach: AttachmentsEnv | undefined;
  /** The signed-in agent, as a pending reply's author. */
  self: () => AgentRef;
  /** The view state of a root's thread. */
  ui: (root: string) => ThreadUi;
  /** A comment's body as the feed shows it (markdown with mentions, a structured answer) and its files. */
  body: (comment: Comment) => JSX.Element;
  /** How a mention chip names its agent (the panel's namer). */
  namer: MentionNamer;
  /** The directory entry of an agent, for its tag; undefined when not loaded. */
  agent: (id: string) => Agent | undefined;
}

/** Who wrote it, when: the meta row shared by a root and its replies, with its markers and, at the end, its actions. */
export function Meta(p: { env: ThreadEnv; author: AgentRef; at: number; surface?: string; children?: JSX.Element; actions?: JSX.Element }): JSX.Element {
  // Resolved once: reading the prop twice (the test and the content) would build the buttons twice.
  const actions = children(() => p.actions);
  return (
    <div class="comment-meta">
      <PresenceDot ui={p.env.presence} agent={p.author} />
      <span class="comment-author">{redactText(`@${p.author.name}`)}</span>
      <ActorTag agent={p.env.agent(p.author.id)} surface={p.surface} presence={p.env.presence} />
      {p.children}
      <span class="spacer" />
      <Show when={actions()}>
        <span class="thread-actions">{actions()}</span>
      </Show>
      <time dateTime={new Date(p.at).toISOString()}>{ago(p.at, p.env.now())}</time>
    </div>
  );
}

/** The resolve write, shared by the light row and the card. */
export function resolveThread(env: ThreadEnv, root: string, busy: (value: boolean) => void, answer?: string): void {
  void env.write("resolve the thread", busy, () => env.controller.resolveThread(root, answer, newIdempotencyKey()));
}

type CardComponent = typeof Card;
let loadedCard: CardComponent | undefined;
let pendingCard: Promise<CardComponent> | undefined;
let drain: typeof import("./Threads").payOwed | undefined;

export async function sendOwedFiles(env: ThreadEnv, ui: ThreadUi): Promise<void> {
  if (env.frozen()) return;
  if (drain === undefined) {
    try {
      await loadCard();
    } catch {
      env.attach?.setNotice("Could not load the attachment uploader. The files are kept.");
      return;
    }
  }
  await drain?.(env, ui);
}

export function resumeReplies(env: ThreadEnv, threads: Iterable<ThreadUi>): void {
  if (env.frozen()) return;
  for (const ui of threads) {
    if (!ui.sending() && ui.owed.length) void sendOwedFiles(env, ui);
  }
}

/** The card's chunk, imported once for every thread; a failure is forgotten, so a retry imports again. */
function loadCard(): Promise<CardComponent> {
  pendingCard ??= import("./Threads").then(
    (m) => {
      drain = m.payOwed;
      return (loadedCard = m.ThreadCard);
    },
    (error: unknown) => {
      pendingCard = undefined;
      throw error;
    },
  );
  return pendingCard;
}

/**
 * A root comment's entry in the feed: its light row, or its thread card
 * once the thread needs one. One `<li>` for both, so the swap keeps the
 * entry's place; focus in the light row moves to the same place in the card.
 */
export function ThreadEntry(p: { env: ThreadEnv; root: Comment; seq: () => number | undefined }): JSX.Element {
  const env = p.env;
  const store = env.controller.store;
  const id = p.root.id;
  const ui = env.ui(id);
  const resolved = (): boolean => {
    env.track();
    return store.threads.resolution(id) !== null;
  };
  // Replies the panel does not hold (the history and the comment list still paging): `list_thread`,
  // also for a light row, since a reply found there makes the thread a card.
  createEffect(() => {
    env.track();
    env.controller.wantThread(id);
  });
  const needed = createMemo((): boolean => {
    env.track();
    return ui.carded || ui.composing() || ui.owed.length > 0 || resolved() || store.threads.repliesOf(id).length > 0 || store.threads.pendingOf(id).length > 0;
  });
  // A chunk loaded earlier (another thread's) shows the card at once, with no light row first.
  const initial = loadedCard !== undefined && needed() ? loadedCard : undefined;
  if (initial !== undefined) ui.carded = true;
  const [card, setCard] = createSignal<CardComponent | undefined>(initial);
  const [failed, setFailed] = createSignal(false);
  let alive = true;
  onCleanup(() => (alive = false));
  let li: HTMLLIElement | undefined;
  const show = (component: CardComponent): void => {
    if (!alive || card() !== undefined) return;
    ui.carded = true;
    // Focus in the light row (its comment or a control) moves to the card's own (the comment, or
    // the resolved line); a composer that is about to take the focus keeps it.
    const hadFocus = li !== undefined && li.contains(document.activeElement);
    const toComposer = ui.focusComposer;
    setCard(() => component);
    if (hadFocus && !toComposer) queueMicrotask(() => li?.querySelector<HTMLElement>('[data-testid="thread-resolved-line"], [data-testid="thread-root"]')?.focus());
  };
  const attempt = (): void => {
    setFailed(false);
    if (loadedCard !== undefined) {
      show(loadedCard);
      return;
    }
    loadCard().then(show, () => {
      if (alive) setFailed(true);
    });
  };
  createEffect(
    on(needed, (need) => {
      if (need && card() === undefined) attempt();
    }),
  );
  return (
    <li class="comment thread" data-testid="comment" data-thread="true" data-id={id} data-seq={p.seq()} data-thread-root={id} data-resolved={resolved() ? "true" : "false"} ref={li}>
      <Show when={card()} fallback={<LightRoot env={env} root={p.root} ui={ui} failed={failed()} retry={attempt} />}>
        {/* Called as Solid's createComponent does (untracked), as `lazyPanel` does. */}
        {(component) => untrack(() => component()({ env, root: p.root, entry: () => li }))}
      </Show>
    </li>
  );
}

/** A root without replies, resolution or composer: the flat comment with "Reply" and "Resolve thread". */
function LightRoot(p: { env: ThreadEnv; root: Comment; ui: ThreadUi; failed: boolean; retry: () => void }): JSX.Element {
  const env = p.env;
  const [busy, setBusy] = createSignal(false);
  return (
    <>
      <article class="thread-comment" tabindex="0" data-testid="thread-root" aria-label={redactText(`Comment by @${p.root.author.name}`)}>
        <Meta
          env={env}
          author={p.root.author}
          at={p.root.created_at}
          surface={p.root.surface}
          actions={
            <Show when={env.mayWrite()}>
              <Button variant="ghost" size="sm" testid="thread-reply-open" shortcut={REPLY_KEY} onClick={() => openComposer(p.ui)}>
                Reply
              </Button>
              {/* Busy blocks a second write (the kit Button) without `disabled`, which would drop the focus
                  that moves to the resolved line once the card shows the resolution. */}
              <Button variant="ghost" size="sm" testid="thread-resolve" disabled={env.frozen()} busy={busy()} onClick={() => resolveThread(env, p.root.id, setBusy)}>
                {busy() ? "Resolving…" : "Resolve thread"}
              </Button>
            </Show>
          }
        />
        {env.body(p.root)}
      </article>
      <Show when={p.failed}>
        <p class="notice error lazy-error" role="alert" data-testid="lazy-error">
          Could not load the thread.{" "}
          <button type="button" class="tool" data-testid="lazy-retry" onClick={() => p.retry()}>
            Retry
          </button>
        </p>
      </Show>
    </>
  );
}
