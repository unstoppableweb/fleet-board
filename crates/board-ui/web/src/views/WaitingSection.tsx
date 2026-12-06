// The item panel's "Waiting on" section (manifest feature `item.waiting`)
// and the quick reply under a question that waits on the signed-in agent.
// Only the item panel uses them, so they load with its lazy chunk
// (`lazy.tsx`); the header's "Waiting on you" stays in `Waiting.tsx`.
// Questions show as text here; the activity feed renders them as markdown.
// A structured wait shows the waited-on agent its question
// form (`QuestionGroupForm`, a lazy chunk) in place of the quick reply, and
// everyone else its questions, read-only.
import { createEffect, createSignal, For, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { countEdits, registerDraft } from "../navGuard";
import { Button } from "../ui/Button";
import { errorCode } from "../api/client";
import { MAX_WAITING_QUESTION, type Agent, type ItemCard, type WaitQuestion } from "../api/types";
import { agentLabel } from "../store/agents";
import type { ItemController } from "../store/itemController";
import { quickReplies, waitIdentity } from "../store/quickReply";
import type { Identity } from "../session";
import { ago } from "./Inbox";
import type { MentionDirectory } from "./MentionField";
import { lazyPanel } from "./lazy";
import type { QuestionGroupFormProps } from "./QuestionGroupForm";
import { addCommentFiles, CommentFiles, reportUpload, type AttachmentsEnv } from "./Attachments";
import { CommentSize, commentBytes, MAX_COMMENT_BYTES } from "./commentLimit";
import { LazyRichInput } from "./richInputLazy";
import { redactText } from "../safeLinks";
import { panelForms, replyDrafts, type Held, type PanelForms } from "./waitingState";
// The read-only question list's rules (`qg-*`): they loaded with the item panel before
// the question summaries became lazy, so this chunk imports them itself.
import "./questions.css";

/**
 * The question form, loaded (with its stylesheet: per-chunk CSS, `lazyPanel`'s `withStyles`)
 * only where a wait has questions. Each host declares its own (dynamic imports only), so no
 * module is shared between the item panel and Waiting on you: a shared chunk would be another
 * name in the entry's preload map.
 */
const QuestionForm = lazyPanel<QuestionGroupFormProps>(() => import("./QuestionGroupForm").then((m) => m.default), "the questions");

// The quick replies' texts are kept for the page's life (`replyDrafts`), wherever the viewer goes, so a
// move or a session switch asks nothing; a reload or closing the tab warns while any is kept, also after
// its section unmounted, as for thread replies and structured answers (`registerDraft(…, "unload")`).
registerDraft("a reply", () => replyDrafts.size > 0, "unload");

const questionCount = (n: number): string => (n === 1 ? "1 question" : `${n} questions`);

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

/** The daemon's refusal of an ask, worded inline; undefined for errors the panel's notice reports. */
function askRefusal(error: unknown): string | undefined {
  const code = errorCode(error);
  if (code === "invalid_request" || code === "not_found") return error instanceof Error ? error.message : "The question could not be asked.";
  return undefined;
}

/**
 * The item panel's "Waiting on" section: the current question (who is
 * waited on, who asked and when, the question as text) with Clear
 * (`clear_waiting`), and "Ask…" (an agent and a question, `set_waiting`;
 * asking again replaces the wait). A comment by the waited-on agent clears
 * it; the event updates the card. Writes follow the panel's rules.
 *
 * Not signed in (`account` other than `signed-in`), it is read-only: the
 * wait alone, if there is one, with who can answer it, and no Ask, Clear or
 * reply.
 */
export function WaitingSection(p: {
  controller: ItemController;
  track: () => void;
  write: Write;
  agents: Accessor<Agent[] | undefined>;
  self: string | null;
  account: Identity;
  now: Accessor<number>;
  directory?: MentionDirectory;
  /** Opens one of the item's attachments in the panel's preview (a question's context); false when not found. */
  openAttachment?: (id: string) => boolean;
  /** The panel's attachments (with the feature): the quick reply attaches files as the comment box does. */
  attach?: AttachmentsEnv;
  /** Opens the Ask form at once: the viewer chose "Ask…" in the panel's light section (`WaitingShell.tsx`). */
  startAsking?: boolean;
}): JSX.Element {
  const [busy, setBusy] = createSignal(false);
  const [asking, setAsking] = createSignal(p.startAsking ?? false);
  const [agent, setAgent] = createSignal("");
  const [question, setQuestion] = createSignal("");
  const [refused, setRefused] = createSignal<string | null>(null);
  // A question typed in the open Ask form asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a question to ask", () => asking() && question().trim() !== ""));
  const card = (): ItemCard | null => {
    p.track();
    return p.controller.store.card;
  };
  const frozen = (): boolean => {
    p.track();
    return p.controller.reloading;
  };
  /** Which question waits: a re-ask (even of the same agent) is another one. */
  const waitId = (): string => waitIdentity(card());
  const candidates = (): Agent[] => (p.agents() ?? []).filter((a) => a.state === "active" && a.id !== p.self);
  const ask = (e: SubmitEvent): void => {
    e.preventDefault();
    const text = question().trim();
    if (busy() || agent() === "" || text === "") return;
    if (new TextEncoder().encode(text).length > MAX_WAITING_QUESTION) {
      setRefused("The question is too long (at most 2 KiB).");
      return;
    }
    setRefused(null);
    let inline: string | null = null;
    void p
      .write("ask the question", setBusy, async () => {
        try {
          await p.controller.setWaiting(agent(), text);
        } catch (error) {
          const why = askRefusal(error);
          if (why === undefined) throw error;
          inline = why;
        }
      })
      .then((ok) => {
        if (!ok) return;
        if (inline !== null) {
          setRefused(inline);
          return;
        }
        setQuestion("");
        setAgent("");
        setAsking(false);
      });
  };
  const clear = (): void => {
    setRefused(null);
    void p.write("clear the question", setBusy, () => p.controller.clearWaiting());
  };
  const readOnly = (): boolean => p.account !== "signed-in" || p.self === null;
  const questions = (): WaitQuestion[] | undefined => {
    const q = card()?.waiting_questions;
    return q !== undefined && q.length > 0 ? q : undefined;
  };
  const mineToAnswer = (): boolean => !readOnly() && p.self !== null && card()?.waiting_on?.id === p.self;
  // The structured wait whose form is shown. It is held after the wait leaves the card,
  // so a viewer whose wait another tab answered (or the asker replaced or cleared) reads
  // why its form closed instead of losing the form mid-answer.
  const [held, setHeld] = createSignal<Held | null>(null);
  // A group the asker replaced while its form was open: kept, closed and read-only, so a
  // drafted answer is never lost; the new group's form shows below it until dismissed.
  const [replaced, setReplaced] = createSignal<readonly { held: Held; why: string }[]>([]);
  const [answered, setAnswered] = createSignal<string | null>(null);
  const formsKey = (): string => `${p.self ?? ""}\n${card()?.id ?? ""}`;
  // Restored once the item is known (before the effect below adopts the card's group), then
  // written back on every change.
  let restored = false;
  createEffect(() => {
    if (restored || card()?.id === undefined || p.self === null) return;
    restored = true;
    const saved = panelForms.get(formsKey());
    if (saved === undefined) return;
    setHeld(saved.held);
    setReplaced(saved.replaced);
    setAnswered(saved.answered);
  });
  createEffect(() => {
    const state: PanelForms = { held: held(), replaced: replaced(), answered: answered() };
    if (!restored) return;
    if (state.held === null && state.replaced.length === 0) panelForms.delete(formsKey());
    else panelForms.set(formsKey(), state);
  });
  createEffect(() => {
    const q = questions();
    if (q === undefined || !mineToAnswer()) return;
    const waitId = card()?.wait_id;
    const before = held();
    if (before !== null && before.waitId === waitId) return;
    if (before !== null && answered() !== (before.waitId ?? "")) {
      const by = answeredBy(before.waitId);
      // Each replaced group keeps its form, however often the asker replaces: none is lost.
      const why = by !== undefined ? `Answered by @${by}.` : "The questions were replaced: your draft stays here, read-only. Answer the new ones below.";
      setReplaced((list) => [...list, { held: before, why }]);
    }
    setHeld({ waitId, questions: q, asker: card()?.waiting_by?.name });
  });
  /** Who answered a structured wait, from its structured answer comment (when loaded). */
  const answeredBy = (waitId: string | undefined): string | undefined => {
    p.track();
    if (waitId === undefined) return undefined;
    return p.controller.store.comments.items.find((c) => c.structured?.wait_id === waitId)?.author.name;
  };
  const closedWhy = (): string | null => {
    const h = held();
    const c = card();
    if (h === null) return null;
    if (c?.waiting_on?.id === p.self && c?.wait_id === h.waitId && questions() !== undefined) return null;
    const by = answeredBy(h.waitId);
    if (by !== undefined) return `Answered by @${by}.`;
    if (c?.waiting_on?.id === p.self && questions() === undefined) return "The questions were replaced by a plain question: your draft stays here, read-only.";
    if (c?.wait_id !== undefined && c.wait_id !== h.waitId) return "The questions were replaced.";
    return "This wait was answered or cleared.";
  };
  /** The held form shows while its wait is live, and after, unless this tab sent the answers. */
  const formShown = (): boolean => {
    const h = held();
    return h !== null && !readOnly() && (closedWhy() === null || answered() !== (h.waitId ?? ""));
  };
  // Whether the quick reply holds text (also after a remount, from `replyDrafts`).
  const [replyHasText, setReplyHasText] = createSignal(false);
  const replies = quickReplies(p.controller);
  onCleanup(registerDraft("a reply", () => [...replies.rows.values()].some((row) => row.sent !== undefined)));
  onCleanup(registerDraft("a reply's files", () => [...replies.rows.values()].some((row) => row.files.length > 0)));
  const showReply = (): boolean => {
    p.track();
    return !readOnly() && (replyHasText() || replies.rows.size > 0 || (mineToAnswer() && questions() === undefined));
  };
  createEffect(() => {
    if (card()?.id !== undefined && p.self !== null) setReplyHasText((replyDrafts.get(formsKey())?.text ?? "").trim() !== "");
  });
  /** The forms on screen, in order: a replaced group's (closed), then the current one. */
  const forms = (): Held[] => {
    const out: Held[] = [];
    if (!readOnly()) for (const old of replaced()) out.push(old.held);
    const h = held();
    if (h !== null && formShown()) out.push(h);
    return out;
  };
  return (
    <Show when={!readOnly() || card()?.waiting_on}>
    <section class="item-section" aria-labelledby="item-waiting-head" data-testid="waiting-section" data-waiting={card()?.waiting_on ? "true" : "false"}>
      <div class="section-head">
        <h3 id="item-waiting-head">Waiting on</h3>
        <span class="spacer" />
        <Show when={!asking() && !readOnly()}>
          <Button variant="secondary" size="sm" testid="waiting-ask" disabled={frozen()} onClick={() => setAsking(true)}>
            {card()?.waiting_on ? "Ask someone else…" : "Ask…"}
          </Button>
        </Show>
      </div>
      {/* Not waiting: the heading and "Ask…" alone, one quiet line. */}
      <Show when={card()?.waiting_on}>
        {(on) => (
          <div class="waiting-block" data-testid="waiting-block" data-agent={on().id}>
            <p class="waiting-who">
              Waiting on <strong data-testid="waiting-on">{redactText(`@${on().name}`)}</strong>
              <span class="muted">
                {" "}
                <Show when={card()?.waiting_by}>{(by) => redactText(`· asked by @${by().name}`)}</Show>
                <Show when={card()?.waiting_since}>{(since) => ` · ${ago(since(), p.now())}`}</Show>
              </span>
            </p>
            {/* Agent-written: a text node, never HTML or markdown, with access links redacted. A structured wait shows its
                questions instead: as the form to the agent it waits on, read-only to everyone else. */}
            <Show
              when={questions()}
              fallback={
                <p class="waiting-text" data-testid="waiting-text">
                  {redactText(card()?.waiting_question ?? "")}
                </p>
              }
            >
              {(q) => (
                <Show when={!mineToAnswer()}>
                  <ul class="qg-summary" data-testid="waiting-questions">
                    <For each={q()}>
                      {(one) => (
                        <li>
                          <span class="qg-summary-header">{redactText(one.header)}</span> <span class="qg-summary-detail">{redactText(one.question)}</span>
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
              )}
            </Show>
            <Show
              when={!readOnly()}
              fallback={
                <p class="muted" data-testid="waiting-sign-in">
                  {redactText(p.account === "reconnecting" ? `Reconnecting… once this tab is signed in as @${on().name}, it can answer here.` : `Sign in as @${on().name} to answer.`)}
                </p>
              }
            >
              <div class="editor-actions">
                <span class="muted">
                  {redactText(questions() !== undefined ? `${questionCount(questions()?.length ?? 0)}: @${on().name} answers them all at once.` : `A comment by @${on().name} answers and clears it.`)}
                </span>
                <span class="spacer" />
                <Button variant="secondary" size="sm" testid="waiting-clear" disabled={busy() || frozen()} onClick={clear}>
                  Clear
                </Button>
              </div>
            </Show>
          </div>
        )}
      </Show>
      {/* Directly below the highlight when the question waits on the viewer; it goes with the wait. */}
      {/* Keyed by the held group itself: a replaced group keeps its form (and its draft). */}
      <For each={forms()}>
        {(h) => {
          const entry = () => replaced().find((r) => r.held === h);
          const isReplaced = (): boolean => entry() !== undefined;
          return (
            <>
              <QuestionForm
                testid={isReplaced() ? "waiting-replaced-form" : "waiting-questions-form"}
                questions={h.questions}
                waitId={h.waitId}
                asker={h.asker}
                directory={p.directory}
                waitingOn={() => card()?.waiting_on?.id}
                // `draftKey(agent, "panel", item, wait)` in questions.ts, spelled out here.
                storeKey={`${p.self ?? ""}\npanel\n${card()?.id ?? ""}\n${h.waitId ?? ""}`}
                openAttachment={p.openAttachment}
                closed={() => entry()?.why ?? closedWhy()}
                submit={async (answers, key) => {
                  // The form never sends without the group's id (it is the guard); kept typed here too.
                  if (h.waitId === undefined) throw new Error("These questions have no wait id.");
                  await p.controller.answerWait(h.waitId, answers, key);
                  setAnswered(h.waitId ?? "");
                }}
              />
              <Show when={isReplaced()}>
                <div class="editor-actions">
                  <span class="spacer" />
                  <Button size="sm" testid="waiting-replaced-dismiss" onClick={() => setReplaced((list) => list.filter((r) => r.held !== h))}>
                    Dismiss the old questions
                  </Button>
                </div>
              </Show>
              {/* The current group's form, closed (answered elsewhere, cleared): it stays, with its
                  draft, until dismissed, across panel closes and remounts. */}
              <Show when={!isReplaced() && closedWhy() !== null}>
                <div class="editor-actions">
                  <span class="spacer" />
                  <Button size="sm" testid="waiting-closed-dismiss" onClick={() => setHeld(null)}>
                    Dismiss
                  </Button>
                </div>
              </Show>
            </>
          );
        }}
      </For>
      <Show when={showReply()}>
        <QuickReply
          replies={replies}
          track={p.track}
          self={p.self}
          write={p.write}
          frozen={frozen}
          asker={card()?.waiting_by?.name}
          wait={waitId}
          directory={p.directory}
          waitingOn={() => card()?.waiting_on?.id}
          draftKey={formsKey()}
          superseded={() => questions() !== undefined}
          closed={() => !mineToAnswer()}
          onText={setReplyHasText}
          attach={p.attach}
        />
      </Show>
      <Show when={asking() && !readOnly()}>
        <form ref={countEdits} class="waiting-form" data-testid="waiting-form" onSubmit={ask}>
          <select class="picker-select" data-testid="waiting-agent" aria-label="Ask whom" value={agent()} onChange={(e) => setAgent(e.currentTarget.value)} disabled={p.agents() === undefined}>
            <option value="">Ask whom…</option>
            <For each={candidates()}>{(a) => <option value={a.id}>{agentLabel(a)}</option>}</For>
          </select>
          <textarea
            class="editor"
            data-testid="waiting-question-input"
            aria-label="Question (plain text, at most 2 KiB)"
            placeholder="What do you need from them?"
            rows={3}
            maxLength={MAX_WAITING_QUESTION}
            value={question()}
            onInput={(e) => {
              setQuestion(e.currentTarget.value);
              setRefused(null);
            }}
          />
          <div class="editor-actions">
            <span class="muted">They are notified and see it in "Waiting on you".</span>
            <span class="spacer" />
            <Button variant="secondary" size="sm" testid="waiting-cancel" disabled={busy()} onClick={() => {
                setAsking(false);
                setRefused(null);
              }}>
              Cancel
            </Button>
            <Button variant="primary" size="sm" type="submit" testid="waiting-submit" disabled={busy() || frozen() || agent() === "" || question().trim() === ""}>
              {busy() ? "Asking…" : "Ask"}
            </Button>
          </div>
        </form>
      </Show>
      <Show when={refused()}>
        {(message) => (
          <p class="notice error pr-invalid" role="alert" data-testid="waiting-error">
            {redactText(message())}
          </p>
        )}
      </Show>
    </section>
    </Show>
  );
}

/**
 * The quick reply under a question that waits on the signed-in agent: a
 * normal comment (`add_comment`, the panel's write rules), which the daemon
 * takes as the answer and clears the wait with; the section's highlight
 * goes once that event arrives. Ctrl or Cmd+Enter posts.
 *
 * - One idempotency key per draft (`DraftKey`), the draft being the text
 *   and the question it answers: a retry after a lost answer posts once,
 *   and a question replaced meanwhile gets a fresh key, never the old
 *   answer's replay.
 * - A reply and its files stay bound to the question it was drafted for.
 * - The box is read-only while posting and once posted, until the clearing
 *   event removes it (or the question is replaced): nothing typed then can
 *   be lost with it.
 */
function QuickReply(p: {
  replies: ReturnType<typeof quickReplies>;
  track: () => void;
  self: string | null;
  write: Write;
  frozen: () => boolean;
  asker: string | undefined;
  wait: () => string;
  directory?: MentionDirectory;
  waitingOn: () => string | undefined;
  /** Where its text is kept for the page's life (by agent and item). */
  draftKey: string;
  /** The asker turned the wait into questions: the reply is kept read-only, with a notice. */
  superseded: () => boolean;
  closed: () => boolean;
  /** Told whether the reply holds text. */
  onText: (has: boolean) => void;
  /** The panel's attachments (with the feature): the quick reply attaches files as the comment box does. */
  attach?: AttachmentsEnv;
}): JSX.Element {
  const kept = replyDrafts.get(p.draftKey);
  const [body, setBodyRaw] = createSignal(kept?.text ?? "");
  /** The question the draft was started for (null: no draft); a kept draft brings its own. */
  const [draftFor, setDraftFor] = createSignal<string | null>(kept?.wait ?? null);
  /** Sets the text and keeps it, with the wait it answers, for the page's life. */
  const setBody = (value: string, wait: string | null = draftFor()): void => {
    setBodyRaw(value);
    if (value.trim() === "" || wait === null) replyDrafts.delete(p.draftKey);
    else replyDrafts.set(p.draftKey, { text: value, wait });
    p.onText(value.trim() !== "");
  };
  const [busy, setBusy] = createSignal(false);
  /** The question a reply was posted for: posted until it is cleared or replaced. */
  const [postedFor, setPostedFor] = createSignal<string | null>(null);
  const posted = (): boolean => postedFor() !== null && postedFor() === p.wait();
  const row = (wait: string) => {
    p.track();
    return p.replies.rows.get(wait);
  };
  const draftWait = (): string | null => {
    const wait = draftFor();
    return wait !== null && row(wait)?.sent === undefined ? wait : null;
  };
  const text = (): string => draftWait() === null ? "" : body();
  const changed = (): boolean => draftWait() !== null && draftWait() !== p.wait();
  const readOnly = (): boolean => busy() || posted() || p.superseded() || p.closed();
  const clear = (): void => {
    setBody("");
    setDraftFor(null);
  };
  const send = (wait: string, run: () => ReturnType<typeof p.replies.retry>): void => {
    const env = p.attach;
    void p
      .write("post the reply", setBusy, async () => {
        const { upload } = await run();
        if (env !== undefined && upload !== undefined) reportUpload(env, upload, "Posted the reply. ");
      })
      .then((ok) => {
        if (!ok) return;
        if (draftFor() === wait) clear();
        setPostedFor(wait);
      });
  };
  const post = (): void => {
    const wait = draftWait();
    const value = text();
    if (wait === null || readOnly() || p.frozen() || value.trim() === "" || commentBytes(value) > MAX_COMMENT_BYTES) return;
    send(wait, () => p.replies.send({ wait, text: value }, p.self));
  };
  const earlier = (): string[] => {
    p.track();
    return [...p.replies.rows.keys()].filter((wait) => wait !== p.wait() || p.closed() || row(wait)?.sent !== undefined);
  };
  const status = (): string => {
    if (p.closed()) return "This question is no longer waiting on you.";
    if (p.superseded()) return "The question became a set of questions: your reply stays here, read-only. Answer them above.";
    if (posted()) return "Posted. The question clears when the update arrives.";
    if (changed()) return "The question changed. Read the new question first.";
    return "Answers with a comment · Ctrl+Enter or ⌘+Enter";
  };
  return (
    <>
    <For each={earlier()}>
      {(wait) => (
        <div class="waiting-reply">
          <Show when={row(wait)?.sent}>
            {(sent) => <p>{redactText(sent().params.body)}</p>}
          </Show>
          <Show when={row(wait)?.files.length}>
            <Show when={wait !== p.wait() || p.closed()}><p class="muted">Picked for an earlier question.</p></Show>
            <p>{redactText(row(wait)?.files.map((file) => file.name).join(", ") ?? "")}</p>
          </Show>
          <div class="editor-actions">
            <Show when={row(wait)?.sent}>
              <Button size="sm" disabled={busy() || p.frozen()} onClick={() => send(wait, () => p.replies.retry(wait))}>Send again</Button>
            </Show>
            <Button size="sm" disabled={busy()} onClick={() => {
              if (row(wait)?.sent !== undefined && draftFor() === wait) clear();
              p.replies.remove(wait);
            }}>Remove</Button>
          </div>
        </div>
      )}
    </For>
    <Show when={row(p.wait())?.sent === undefined && (!p.closed() || text().trim() !== "") && (!p.superseded() || text().trim() !== "")}>
    <form
      ref={countEdits}
      class="waiting-reply"
      data-testid="waiting-reply"
      onSubmit={(e) => {
        e.preventDefault();
        post();
      }}
    >
      {/* The rich input, as in the comment box: `@` picks a member as a chip. */}
      <LazyRichInput
        testid="waiting-reply-text"
        label="Reply (markdown)"
        size="reply"
        readOnly={readOnly()}
        placeholder={p.asker ? `Reply to @${p.asker}` : "Reply"}
        value={text()}
        directory={p.directory}
        waitingOn={p.waitingOn}
        onFiles={p.attach ? (chosen) => {
          if (readOnly() || changed()) return;
          const wait = p.wait();
          addCommentFiles(row(wait)?.files ?? [], chosen, (files) => p.replies.setFiles(wait, files), (notice) => p.attach?.setNotice(notice));
        } : undefined}
        onInput={(value) => {
          // A draft belongs to the question shown when it was started.
          if (value.trim() === "") setDraftFor(null);
          else if (draftWait() === null) setDraftFor(p.wait());
          setBody(value);
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter" && (e.ctrlKey || e.metaKey) && !e.isComposing) {
            e.preventDefault();
            post();
          }
        }}
      />
      <div class="editor-actions">
        <span class="muted" role="status" data-testid="waiting-reply-status" data-changed={changed() ? "true" : "false"}>
          {status()}
        </span>
        <span class="spacer" />
        <Show when={p.superseded() || p.closed() || changed()}>
          <Button size="sm" testid="waiting-reply-dismiss" disabled={busy()} onClick={clear}>
            Dismiss
          </Button>
        </Show>
        <CommentSize text={text()} />
        <Show when={p.attach && !p.closed() ? p.wait() : null} keyed>
          {(wait) => <CommentFiles files={() => row(wait)?.files ?? []} setFiles={(files) => { if (!busy()) p.replies.setFiles(wait, files); }} disabled={() => readOnly() || changed() || p.frozen()} setNotice={(notice) => p.attach?.setNotice(notice)} />}
        </Show>
        <Button variant="primary" size="sm" type="submit" testid="waiting-reply-post" disabled={readOnly() || p.frozen() || text().trim() === "" || commentBytes(text()) > MAX_COMMENT_BYTES}>
          {busy() ? "Posting…" : "Reply"}
        </Button>
      </div>
    </form>
    </Show>
    </>
  );
}
