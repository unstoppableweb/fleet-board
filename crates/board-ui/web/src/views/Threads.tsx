// Comment threads on the item panel and the task page
// (manifest feature `comment.threads`), following Linear's comment threads:
// each root comment is a card with its replies under it, in creation order,
// and a "Leave a reply" composer at its end. A thread with more than three
// replies shows the first, "N more replies" and the last. A resolved thread
// is one line (resolved, by whom, the answer reply kept visible) that
// expands to the whole thread with Reopen. `R` replies to the focused
// comment's thread. A lazy chunk of its own, loaded only when a thread needs
// its card (`threadRoot.tsx`, in the item panel's chunk, shows a root without
// replies as a light row until then); the composer is the lazy rich input.
// The rules (replies by root, resolutions by seq, pending replies) are the
// store's (`store/threads.ts`).
import { createComputed, createEffect, createMemo, createSignal, For, on, onCleanup, Show, type JSX } from "solid-js";
import type { Agent, Comment, MentionOccurrence } from "../api/types";
import { isMentionAt } from "../mentions";
import { countEdits } from "../navGuard";
import { newIdempotencyKey } from "../api/client";
import { redactText } from "../safeLinks";
import { isNotMember, type UploadOutcome } from "../store/itemController";
import { collapseReplies, type PendingReply, type Resolution } from "../store/threads";
import { resolvedExcerpt } from "./threadExcerpt";
import { ago } from "../time";
import { Button } from "../ui/Button";
import { Badge } from "../ui/Marker";
import { CheckIcon } from "../ui/icons";
import { keyLabel } from "../ui/shortcuts";
import { addCommentFiles, CommentFiles, reportUpload } from "./Attachments";
import { CommentSize, commentBytes, MAX_COMMENT_BYTES } from "./commentLimit";
import { Markdown } from "./Markdown";
import { LazyRichInput } from "./richInputLazy";
import { onBoardEnd } from "../store/onBoardEnd";
import { keptUis, Meta, openComposer, REPLY_KEY, resolveThread, type OwedFile, type ThreadEnv, type ThreadUi } from "./threadRoot";
import "../ui/field.css";
import "../styles/threads.css";

// A thread whose board ended is cleared in place, since an open panel holds the same state. Its
// `owed` list is replaced, not emptied: an action that holds the old list adds nothing to the thread.
onBoardEnd(keptUis, (ui) => ui.board, (ui) => {
  ui.setDraft("");
  ui.setFiles([]);
  ui.setComposing(false);
  ui.setSending(false);
  ui.owed = [];
  ui.keys.settle();
});

const LINE = '[data-testid="thread-resolved-line"]';
const ROOT = '[data-testid="thread-root"]';
const RESOLVE = '[data-testid="thread-resolve"]';
const replyAt = (id: string): string => `[data-testid="thread-reply"][data-id="${CSS.escape(id)}"]`;

/**
 * A thread's card, inside its feed entry's `<li>` (`ThreadEntry`, which owns the entry's attributes;
 * `entry` is that `<li>`).
 *
 * The stream never steals focus (docs/design/interaction.md): a thread resolved while its composer is
 * open, or while the focus is in it, stays open (its resolved line on top) until the composer closes or
 * the focus leaves it. When a swap removes the focused control, the focus moves to its counterpart:
 * Resolve to the resolved line, Reopen to Resolve thread, a reply to the same reply, anything else to the
 * line or the comment. Busy controls keep the focus (`busy`, never `disabled`), as the light row's do.
 */
export function ThreadCard(p: { env: ThreadEnv; root: Comment; entry: () => HTMLLIElement | undefined }): JSX.Element {
  const env = p.env;
  const store = env.controller.store;
  const id = p.root.id;
  const ui = env.ui(id);
  const [busy, setBusy] = createSignal(false);
  /** The reply whose "Resolve with this reply" is in flight. */
  const [answering, setAnswering] = createSignal<string | undefined>();
  const replies = (): readonly Comment[] => {
    env.track();
    return store.threads.repliesOf(id);
  };
  const pending = (): readonly PendingReply[] => {
    env.track();
    return store.threads.pendingOf(id);
  };
  const resolution = (): Resolution | null => {
    env.track();
    return store.threads.resolution(id);
  };
  const answer = (): Comment | undefined => {
    const chosen = resolution()?.answer;
    return chosen === undefined ? undefined : replies().find((r) => r.id === chosen);
  };
  // A reopened thread shows whole again; resolving it again shows its line.
  createEffect(() => {
    if (resolution() === null) ui.setOpened(false);
  });
  /** The focused element, when it is in this thread's entry. */
  const focused = (): HTMLElement | null => {
    const active = document.activeElement;
    const li = p.entry();
    return li !== undefined && active instanceof HTMLElement && li.contains(active) ? active : null;
  };
  const focusTo = (selector: string): void => {
    queueMicrotask(() => p.entry()?.querySelector<HTMLElement>(selector)?.focus());
  };
  // Held open: resolved while the focus was in the thread (not on the control that resolved it).
  let held = false;
  const [left, setLeft] = createSignal(0);
  let wasResolved = false;
  let wasComposing = false;
  /**
   * Resolved, and shown as its line. A memo (run before the DOM changes), so the focus it reads is the
   * one the change would remove.
   */
  const collapsed = createMemo((before: boolean | undefined): boolean => {
    left();
    const resolved = resolution() !== null;
    const composing = ui.composing();
    const arrived = before !== undefined && resolved && !wasResolved;
    const composed = wasComposing && !composing;
    wasResolved = resolved;
    wasComposing = composing;
    if (!resolved || ui.opened()) held = false;
    else if (composing) held = false;
    else if (composed) held = false;
    else if (arrived && before === false) {
      const at = focused();
      held = at !== null && at.closest(`${RESOLVE}, [data-testid="thread-resolve-with"]`) === null;
    }
    return resolved && !ui.opened() && !composing && !held;
  });
  // The focus leaves a held thread (not a control removed by a re-render, not the window losing focus):
  // it shows its line.
  createEffect(() => {
    const li = p.entry();
    if (li === undefined) return;
    const out = (e: FocusEvent): void => {
      const from = e.target;
      if (!held || !(from instanceof Node)) return;
      queueMicrotask(() => {
        if (!held || !from.isConnected || !document.hasFocus() || li.contains(document.activeElement)) return;
        held = false;
        setLeft((n) => n + 1);
      });
    };
    li.addEventListener("focusout", out);
    onCleanup(() => li.removeEventListener("focusout", out));
  });
  // A swap that removes the focused control (resolved, reopened, collapsed or opened) hands the focus to
  // its counterpart once the DOM has changed. Run before the DOM changes, to know what had the focus.
  createComputed(
    on(
      [() => resolution() === null, collapsed],
      () => {
        const at = focused();
        if (at === null) return;
        queueMicrotask(() => {
          const li = p.entry();
          if (at.isConnected || li === undefined) return;
          const active = document.activeElement;
          if (active !== null && active !== document.body) return;
          const find = (selector: string): HTMLElement | null => li.querySelector<HTMLElement>(selector);
          const testid = at.dataset.testid;
          const reply = at.closest<HTMLElement>('[data-testid="thread-reply"]')?.dataset.id;
          const target =
            testid === "thread-reopen"
              ? (find(RESOLVE) ?? find(ROOT))
              : testid === "thread-resolve" || testid === "thread-resolve-with"
                ? (find(LINE) ?? find(ROOT))
                : ((reply === undefined ? null : find(replyAt(reply))) ?? find(LINE) ?? find(ROOT));
          target?.focus();
        });
      },
      { defer: true },
    ),
  );
  const resolve = (with_?: string): void => {
    setAnswering(with_);
    resolveThread(env, id, setBusy, with_);
  };
  const reopen = (): void => {
    void env.write("reopen the thread", setBusy, () => env.controller.reopenThread(id, newIdempotencyKey()));
  };
  /** The line expands or collapses the thread; a thread held open collapses (an open composer keeps it open). */
  const toggle = (): void => {
    if (collapsed()) ui.setOpened(true);
    else if (ui.opened()) ui.setOpened(false);
    else if (held) {
      held = false;
      setLeft((n) => n + 1);
    }
  };
  const shown = () => collapseReplies(replies(), ui.expanded());
  /** "N more replies": all replies show, and the focus goes to the first one it showed. */
  const showAll = (): void => {
    const first = replies()[shown().head.length];
    ui.setExpanded(true);
    if (first !== undefined) focusTo(replyAt(first.id));
  };
  const replyRow = (reply: Comment): JSX.Element => (
    <ReplyRow env={env} reply={reply} answer={resolution()?.answer === reply.id} resolved={resolution() !== null} busy={busy()} resolving={busy() && answering() === reply.id} resolve={resolve} />
  );
  return (
    <>
      <Show when={resolution()}>
        {(done) => (
          // Named by its text (resolved, by whom, the root's author and first line) and `aria-expanded`.
          <button type="button" class="thread-resolved-line" data-testid="thread-resolved-line" aria-expanded={!collapsed()} onClick={toggle}>
            <span class="thread-resolved-mark">
              <CheckIcon />
            </span>
            <span class="thread-resolved-text" data-testid="thread-resolved-by">
              Resolved{done().by !== undefined ? redactText(` by @${done().by?.name}`) : ""}
            </span>
            <Show when={collapsed()}>
              <span class="thread-excerpt muted">
                {redactText(`@${p.root.author.name}`)}: {resolvedExcerpt(p.root.body)}
              </span>
            </Show>
            <span class="spacer" />
            <time dateTime={new Date(done().at).toISOString()}>{ago(done().at, env.now())}</time>
          </button>
        )}
      </Show>
      <Show
        when={!collapsed()}
        fallback={
          // Resolved and collapsed: the answer stays in view under the line.
          <Show when={answer()}>
            {(chosen) => <ol class="thread-replies" data-testid="thread-replies">{replyRow(chosen())}</ol>}
          </Show>
        }
      >
        <article class="thread-comment" tabindex="0" data-testid="thread-root" aria-label={redactText(`Comment by @${p.root.author.name}`)}>
          <Meta
            env={env}
            author={p.root.author}
            at={p.root.created_at}
            surface={p.root.surface}
            actions={
              <Show when={env.mayWrite()}>
                <Show
                  when={resolution() === null}
                  fallback={
                    <Button variant="ghost" size="sm" testid="thread-reopen" disabled={env.frozen()} busy={busy()} onClick={reopen}>
                      {busy() ? "Reopening…" : "Reopen"}
                    </Button>
                  }
                >
                  <Button variant="ghost" size="sm" testid="thread-resolve" disabled={env.frozen()} busy={busy()} onClick={() => resolve()}>
                    {busy() && answering() === undefined ? "Resolving…" : "Resolve thread"}
                  </Button>
                </Show>
              </Show>
            }
          />
          {env.body(p.root)}
        </article>
        <Show when={replies().length > 0 || pending().length > 0}>
          <ol class="thread-replies" data-testid="thread-replies">
            <For each={shown().head}>{replyRow}</For>
            <Show when={shown().hidden > 0}>
              <li class="thread-more">
                <Button variant="ghost" size="sm" testid="thread-more" aria-expanded={false} onClick={showAll}>
                  {`${shown().hidden} more replies`}
                </Button>
              </li>
            </Show>
            <For each={shown().tail}>{replyRow}</For>
            <For each={pending()}>
              {(reply) => (
                <li class="thread-reply" data-testid="thread-reply-pending" data-pending="true" aria-busy="true">
                  <Meta env={env} author={reply.author} at={reply.created_at}>
                    <span class="muted">Sending…</span>
                  </Meta>
                  <Markdown text={reply.body} class="comment-body" testid="comment-body" mentions={pendingMentions(reply.body, env.directory?.agents())} namer={env.namer} />
                </li>
              )}
            </For>
          </ol>
        </Show>
        <Show when={env.mayWrite()}>
          <Composer env={env} root={id} ui={ui} closed={() => focusTo(LINE)} />
        </Show>
      </Show>
    </>
  );
}

function ReplyRow(p: { env: ThreadEnv; reply: Comment; answer: boolean; resolved: boolean; busy: boolean; resolving: boolean; resolve: (answer?: string) => void }): JSX.Element {
  return (
    <li class="thread-reply" tabindex="0" data-testid="thread-reply" data-id={p.reply.id} data-answer={p.answer ? "true" : undefined} aria-label={redactText(`Reply by @${p.reply.author.name}${p.answer ? ", the answer" : ""}`)}>
      <Meta
        env={p.env}
        author={p.reply.author}
        at={p.reply.created_at}
        surface={p.reply.surface}
        actions={
          p.resolved || !p.env.mayWrite() ? undefined : (
            <Button variant="ghost" size="sm" testid="thread-resolve-with" disabled={p.env.frozen()} busy={p.busy} onClick={() => p.resolve(p.reply.id)}>
              {p.resolving ? "Resolving…" : "Resolve with this reply"}
            </Button>
          )
        }
      >
        <Show when={p.answer}>
          <Badge tone="success" testid="thread-answer">
            Answer
          </Badge>
        </Show>
      </Meta>
      {p.env.body(p.reply)}
    </li>
  );
}

/**
 * The thread's "Leave a reply" composer: a quiet trigger that opens the
 * rich input in place (mentions, paste to attach). Ctrl/Cmd+Enter or Reply
 * sends; the reply shows at once and the box closes, and stays closed until
 * the write settles (`ThreadUi.sending`). A refusal brings the text and files
 * back, so nothing typed is lost. The thread's draft is kept for the page's
 * life (`keptThreadUi`), with any files a closed panel still owes to a posted
 * reply; a reload or closing the tab warns (`navGuard.ts`, "unload").
 */
function Composer(p: { env: ThreadEnv; root: string; ui: ThreadUi; closed: () => void }): JSX.Element {
  const env = p.env;
  const ui = p.ui;
  let form: HTMLFormElement | undefined;
  let trigger: HTMLButtonElement | undefined;
  const open = (): void => openComposer(ui);
  /** Closes the box; the focus goes back to its trigger, or to the resolved line when the thread collapses with it. */
  const close = (): void => {
    ui.setComposing(false);
    queueMicrotask(() => (trigger?.isConnected === true ? trigger.focus() : p.closed()));
  };
  const blocked = (): boolean => env.frozen();
  const send = (e: SubmitEvent): void => {
    e.preventDefault();
    const text = ui.draft();
    if (text.trim() === "" || blocked() || ui.sending() || commentBytes(text) > MAX_COMMENT_BYTES) return;
    const chosen = env.attach === undefined ? [] : ui.files();
    const key = ui.keys.for(text);
    // Taken at the start: the files follow only while access has not ended since, and after a known
    // loss of the board neither they nor the draft return to the thread.
    const since = env.controller.rpc.access?.generation;
    const owed = ui.owed;
    // Shown at once (pending in the thread); the box closes, no new draft starts while it is in flight,
    // and a refusal brings the text back.
    ui.setDraft("");
    ui.setFiles([]);
    close();
    void env
      .write("reply", ui.setSending, async () => {
        const written = await env.controller.addReply(p.root, text, env.self(), key);
        ui.keys.settle(key);
        if (chosen.length === 0 || env.attach === undefined) return;
        owed.push({ reply: written.id, files: chosen.map((file) => ({ file, key: newIdempotencyKey() })) });
        await payOwed(env, ui, since);
      })
      .then((ok) => {
        if (ok || ui.owed !== owed) return;
        // Refused: no ghost reply stays (the store dropped it); the text and files come back (no newer
        // draft can exist: the box stayed closed), and a retry of the same text reuses its key.
        ui.setDraft(text);
        ui.setFiles(chosen);
        if (env.mayWrite()) open();
        else ui.setComposing(true);
      });
  };
  return (
    <Show
      when={ui.composing()}
      fallback={
        <button type="button" class="ui-input thread-reply-trigger" data-testid="thread-reply-open" aria-disabled={ui.sending() ? "true" : undefined} ref={trigger} onClick={open}>
          <span>{ui.sending() ? "Sending your reply…" : ui.draft() === "" ? "Leave a reply" : "Continue your reply"}</span>
          <kbd class="thread-reply-key" aria-hidden="true">
            {keyLabel(REPLY_KEY)}
          </kbd>
        </button>
      }
    >
      {/* `data-draft`: Escape on its buttons never closes the panel under the reply. */}
      <form class="thread-reply-form" data-testid="thread-reply-form" data-draft onSubmit={send} ref={(el) => countEdits((form = el))}>
        <LazyRichInput
          value={ui.draft()}
          onInput={ui.setDraft}
          directory={env.directory}
          waitingOn={env.waitingOn}
          label="Reply (markdown)"
          placeholder="Leave a reply"
          testid="thread-reply-text"
          size="reply"
          ref={(element) => {
            if (!ui.focusComposer) return;
            ui.focusComposer = false;
            queueMicrotask(() => element.focus());
          }}
          onFiles={env.attach ? (chosen) => !blocked() && addCommentFiles(ui.files(), chosen, ui.setFiles, (text) => env.attach?.setNotice(text)) : undefined}
          onKeyDown={(e) => {
            if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
              e.preventDefault();
              form?.requestSubmit();
            } else if (e.key === "Escape" && ui.draft().trim() === "" && ui.files().length === 0) {
              // An empty box closes; one with a draft keeps its Escape (nothing typed is lost).
              e.preventDefault();
              close();
            }
          }}
        />
        <div class="editor-actions">
          <Show when={env.attach}>
            <CommentFiles files={ui.files} setFiles={ui.setFiles} disabled={blocked} setNotice={(text) => env.attach?.setNotice(text)} />
          </Show>
          <span class="spacer" />
          <CommentSize text={ui.draft()} />
          <Button
            variant="ghost"
            size="sm"
            testid="thread-reply-cancel"
            onClick={() => {
              ui.setDraft("");
              ui.setFiles([]);
              close();
            }}
          >
            Cancel
          </Button>
          <Button variant="secondary" size="sm" type="submit" testid="thread-reply-send" disabled={blocked() || ui.draft().trim() === "" || commentBytes(ui.draft()) > MAX_COMMENT_BYTES}>
            Reply
          </Button>
        </div>
      </form>
    </Show>
  );
}

/**
 * Attaches a posted reply's files, one at a time, each with its own idempotency key, and says on the
 * panel what failed. If the panel closes or cannot start uploads, it says nothing and
 * returns every file that did not land, a file refused before the close too: the caller keeps them
 * owed to the reply (`ThreadUi.owed`), so the next panel sends them again or reports them, and a close
 * never loses a file with no word.
 */
async function attachFiles(env: ThreadEnv, reply: string, files: readonly OwedFile[], stopped: () => boolean): Promise<{ left: OwedFile[]; refusal?: UploadOutcome["failed"][number] }> {
  const controller = env.controller;
  const outcome: UploadOutcome = { attached: [], failed: [] };
  const missed: OwedFile[] = [];
  for (const [index, owed] of files.entries()) {
    if (stopped() || controller.isDisposed || env.frozen()) return { left: [...missed, ...files.slice(index)] };
    const file = owed.file;
    let one: UploadOutcome;
    try {
      one = await controller.uploadAttachments([{ name: file.name, blob: file, key: owed.key }], reply);
    } catch (error) {
      one = { attached: [], failed: [{ name: file.name, error }] };
    }
    const failure = one.failed[0];
    if (failure !== undefined) {
      if (isNotMember(failure.error)) return { left: [...missed, ...files.slice(index)], refusal: failure };
      missed.push(owed);
    }
    outcome.attached.push(...one.attached);
    outcome.failed.push(...one.failed);
  }
  if (stopped() || controller.isDisposed || env.frozen()) return { left: missed };
  if (env.attach !== undefined) reportUpload(env.attach, outcome, "Posted the comment. ");
  return { left: [] };
}

/**
 * A new panel attaches the files that a closed one owed to this thread's posted replies. Each file is
 * sent again with the idempotency key of its first upload, so the daemon replays an upload that
 * landed (or still lands: the close cut off only the answer) instead of adding a second copy, and two
 * files of the same name and size stay two files. What this panel cannot send either (it closed too)
 * stays owed.
 */
export async function payOwed(env: ThreadEnv, ui: ThreadUi, since = env.controller.rpc.access?.generation): Promise<void> {
  if (env.attach === undefined) return;
  const list = ui.owed;
  // No further file is sent after an access end; what was not sent stays owed for a later action.
  const stopped = (): boolean => ui.owed !== list || env.controller.rpc.access?.generation !== since;
  for (const owed of [...list]) {
    if (owed.busy === true) continue;
    owed.busy = true;
    while (owed.files.length > 0 && !stopped() && !env.frozen() && !env.controller.isDisposed) {
      const result = await attachFiles(env, owed.reply, owed.files, stopped);
      owed.files = result.left;
      if (result.refusal !== undefined) {
        owed.busy = false;
        if (!env.controller.isDisposed) env.attach.handled(result.refusal.error);
        return;
      }
    }
    owed.busy = false;
    if (owed.files.length === 0) list.splice(list.indexOf(owed), 1);
  }
  if (stopped() && ui.owed === list && list.length > 0) env.attach.setNotice("Access changed, so not every file was sent. The rest are kept.");
}

/**
 * A reply still sending names its mentions as the daemon will (`@name` of a known agent, by the
 * daemon's boundary rule), so its chips show at once; its event then brings the real ones.
 */
function pendingMentions(text: string, agents: readonly Agent[] | undefined): MentionOccurrence[] {
  if (agents === undefined || !text.includes("@")) return [];
  const byName = new Map(agents.map((agent) => [agent.name.toLowerCase(), agent]));
  const out: MentionOccurrence[] = [];
  for (const match of text.matchAll(/@([A-Za-z0-9._-]+)/g)) {
    const name = (match[1] ?? "").replace(/[.-]+$/, "").toLowerCase();
    const agent = byName.get(name);
    const start = match.index;
    if (agent === undefined || !isMentionAt(text, start, start + 1 + name.length, name)) continue;
    // UTF-8 offsets, as the daemon's (a name is ASCII).
    out.push({ agent: { id: agent.id, name: agent.name }, start: new TextEncoder().encode(text.slice(0, start)).length, len: 1 + name.length });
  }
  return out;
}
