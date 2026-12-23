// The item panel's "Waiting on" section (manifest feature `item.waiting`)
// and the quick reply under a question that waits on the signed-in agent.
// Only the item panel uses them, so they load with its lazy chunk
// (`lazy.tsx`); the header's "Waiting on you" stays in `Waiting.tsx`.
// Questions show as text here; the activity feed renders them as markdown.
// A structured wait shows the waited-on agent its question
// form (`QuestionGroupForm`, a lazy chunk) in place of the quick reply, and
// everyone else its questions, read-only.
import { batch, createEffect, createSignal, For, onCleanup, Show, untrack, type Accessor, type JSX, type Signal } from "solid-js";
import { countEdits, registerDraft } from "../navGuard";
import { Button } from "../ui/Button";
import { errorCode } from "../api/client";
import { MAX_WAITING_QUESTION, type Agent, type ItemCard, type WaitQuestion } from "../api/types";
import { agentLabel } from "../store/agents";
import type { ItemController } from "../store/itemController";
import { onBoardEnd } from "../store/onBoardEnd";
import { createReadKey } from "./readKey";
import { blankAfterSave, editReplyDraft, quickReplyReadOnly, saveReplyDraft, sendQuickReply, waitIdentity, type BlankText, type ReplyDraft } from "../store/quickReply";
import type { Identity } from "../session";
import { ago } from "./Inbox";
import type { MentionDirectory } from "./MentionField";
import { lazyPanel } from "./lazy";
import type { QuestionGroupFormProps } from "./QuestionGroupForm";
import { CommentSize, commentBytes, MAX_COMMENT_BYTES } from "./commentLimit";
import { LazyRichInput } from "./richInputLazy";
import { redactText } from "../safeLinks";
import { panelForms, replyDrafts, type Held, type PanelForms } from "./waitingState";
// The read-only question list's rules (`qg-*`): they loaded with the item panel before
// the question summaries became lazy, so this chunk imports them itself.
import "./questions.css";

/**
 * The question form, loaded (with its stylesheet: per-chunk CSS, `lazyPanel`)
 * only where a wait has questions. Each host declares its own (dynamic imports only), so no
 * module is shared between the item panel and Waiting on you: a shared chunk would be another
 * name in the entry's preload map.
 */
const QuestionForm = lazyPanel<QuestionGroupFormProps>(() => import("./QuestionGroupForm").then((m) => m.default), "the questions");

// The quick replies' texts are kept for the page's life (`replyDrafts`), wherever the viewer goes, so a
// move or a session switch asks nothing; a reload or closing the tab warns while any is kept, also after
// its section unmounted, as for thread replies and structured answers (`registerDraft(…, "unload")`).
registerDraft("a reply", () => replyDrafts.size > 0, "unload");

// Only this section fills `panelForms` and `replyDrafts`: by key, the board of the item each was made on.
const formBoards = new Map<string, string>();
onBoardEnd(formBoards, (board) => board, (_board, key) => {
  panelForms.delete(key);
  replyDrafts.delete(key);
});

const questionCount = (n: number): string => (n === 1 ? "1 question" : `${n} questions`);

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

/** The daemon's refusal of an ask, worded inline; undefined for errors the panel's notice reports. */
function askRefusal(error: unknown): string | undefined {
  const code = errorCode(error);
  if (code === "invalid_request" || code === "not_found") return error instanceof Error ? error.message : "The question could not be asked.";
  return undefined;
}

type SectionProps = {
  controller: ItemController;
  track: () => void;
  write: Write;
  beginWrite: () => () => void;
  agents: Accessor<Agent[] | undefined>;
  self: string | null;
  account: Identity;
  readOnly?: boolean;
  now: Accessor<number>;
  directory?: MentionDirectory;
  /** Opens one of the item's attachments in the panel's preview (a question's context); false when not found. */
  openAttachment?: (id: string) => boolean;
  features?: readonly string[];
  /** Opens the Ask form at once: the viewer chose "Ask…" in the panel's light section (`WaitingShell.tsx`). */
  startAsking?: boolean;
};

/** The Ask form as typed: outside the view of read data, which an access end builds again. */
interface Ask {
  asking: Signal<boolean>;
  agent: Signal<string>;
  question: Signal<string>;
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
export function WaitingSection(p: SectionProps): JSX.Element {
  const typed: Ask = { asking: createSignal(p.startAsking ?? false), agent: createSignal(""), question: createSignal("") };
  // A question typed in the open Ask form asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a question to ask", () => typed.asking[0]() && typed.question[0]().trim() !== ""));
  let board: string | undefined;
  const key = createReadKey(
    p.controller.rpc.access!,
    () => (board = p.controller.store.card?.board_id ?? board),
    // Moves at each read of the item as a whole (`ItemController.load`).
    () => (p.track(), p.controller.timeline),
    (named) => {
      if (named !== undefined) {
        batch(() => {
          typed.asking[1](false);
          typed.agent[1]("");
          typed.question[1]("");
        });
      }
      void p.controller.load().catch(() => undefined);
    },
  );
  createEffect(() => {
    // Read while the card is held, so an end after it is gone still knows the board.
    p.track();
    board = p.controller.store.card?.board_id ?? board;
  });
  return (
    <Show when={key()} keyed>
      {(_key: number) => Waits(p, typed)}
    </Show>
  );
}

function Waits(p: SectionProps, typed: Ask): JSX.Element {
  const [busy, setBusy] = createSignal(false);
  const [asking, setAsking] = typed.asking;
  let replaceWait: string | undefined;
  const [agent, setAgent] = typed.agent;
  const [question, setQuestion] = typed.question;
  const [refused, setRefused] = createSignal<string | null>(null);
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
    if (commentBytes(text) > MAX_WAITING_QUESTION) {
      setRefused("The question is too long (at most 2 KiB).");
      return;
    }
    setRefused(null);
    void p.write("ask the question", setBusy, async () => {
      try {
        const changed = await p.controller.setWaiting(agent(), text, replaceWait);
        if (changed) {
          replaceWait = changed;
          setRefused("Question changed. Ask again to replace it.");
          return;
        }
      } catch (error) {
        const why = askRefusal(error);
        if (why === undefined) throw error;
        setRefused(why);
        return;
      }
      setQuestion("");
      setAgent("");
      setAsking(false);
    });
  };
  /** Clears the rendered wait: its id (`wait.identity`) and the version at the press; a replacement question is refused. */
  const clear = (wait: string | undefined): void => {
    setRefused(null);
    const target = { ...(wait !== undefined && p.features?.includes("wait.identity") ? { wait } : {}), version: card()?.version };
    void p.write("clear the question", setBusy, () => p.controller.clearWaiting(target));
  };
  const readOnly = (): boolean => p.readOnly === true || p.account !== "signed-in" || p.self === null;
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
  // The board of the item, noted for what is kept by item (`formBoards`).
  createEffect(() => {
    const board = card()?.board_id;
    if (board) formBoards.set(formsKey(), board);
  });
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
      const why = by !== undefined ? `Answered by @${by}.` : "The questions were replaced. Answer the new questions below.";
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
    if (c?.waiting_on?.id === p.self && questions() === undefined) return "The questions were replaced by a plain question.";
    if (c?.wait_id !== undefined && c.wait_id !== h.waitId) return "The questions were replaced.";
    return "This wait was answered or cleared.";
  };
  /** The held form shows while its wait is live, and after, unless this tab sent the answers. */
  const formShown = (): boolean => {
    const h = held();
    return h !== null && !readOnly() && (closedWhy() === null || answered() !== (h.waitId ?? ""));
  };
  const [draftTick, setDraftTick] = createSignal(0);
  const showReply = (): boolean => {
    draftTick();
    return !readOnly() && (replyDrafts.has(formsKey()) || (mineToAnswer() && questions() === undefined));
  };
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
          <Button variant="secondary" size="sm" testid="waiting-ask" disabled={frozen()} onClick={() => {
            replaceWait = card()?.wait_id;
            setAsking(true);
          }}>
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
                <Show when={p.account !== "signed-in"}>
                  <p class="muted" data-testid="waiting-sign-in">
                    {redactText(p.account === "reconnecting" ? `Reconnecting… once this tab is signed in as @${on().name}, it can answer here.` : `Sign in as @${on().name} to answer.`)}
                  </p>
                </Show>
              }
            >
              <div class="editor-actions">
                <span class="muted">
                  {redactText(questions() !== undefined ? `${questionCount(questions()?.length ?? 0)}: @${on().name} answers them all at once.` : `A comment by @${on().name} answers and clears it.`)}
                </span>
                <span class="spacer" />
                {/* Keyed by the wait: a replacement question mounts a new button, so a press begun on the old one clicks nothing. */}
                <Show when={(mineToAnswer() || card()?.waiting_by?.id === p.self) && waitId()} keyed>
                  {(_wait: string) => {
                    const wait = untrack(() => card()?.wait_id);
                    return (
                      <Button variant="secondary" size="sm" testid="waiting-clear" disabled={busy() || frozen()} onClick={() => clear(wait)}>
                        Clear
                      </Button>
                    );
                  }}
                </Show>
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
                board={card()?.board_id}
                openAttachment={p.openAttachment}
                closed={() => entry()?.why ?? closedWhy()}
                compactClosed
                beginWrite={p.beginWrite}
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
      <Show when={showReply() ? formsKey() : undefined} keyed>
        {(key) => (
          <QuickReply
            controller={p.controller}
            self={p.self}
            write={p.write}
            frozen={frozen}
            asker={card()?.waiting_by?.name}
            wait={waitId}
            directory={p.directory}
            waitingOn={() => card()?.waiting_on?.id}
            draftKey={key}
            superseded={() => questions() !== undefined}
            closed={() => !mineToAnswer()}
            draftsChanged={() => setDraftTick((tick) => tick + 1)}
            features={p.features}
          />
        )}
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

function QuickReply(p: {
  controller: ItemController;
  self: string | null;
  write: Write;
  frozen: () => boolean;
  asker: string | undefined;
  wait: () => string;
  directory?: MentionDirectory;
  waitingOn: () => string | undefined;
  draftKey: string;
  superseded: () => boolean;
  closed: () => boolean;
  draftsChanged: () => void;
  features?: readonly string[];
}): JSX.Element {
  const [drafts, setDrafts] = createSignal(replyDrafts.get(p.draftKey) ?? []);
  const [sending, setSending] = createSignal<string | null>(null);
  const [postedFor, setPostedFor] = createSignal<string | null>(null);
  const currentWait = (): string | null => p.closed() || p.superseded() ? null : p.wait();
  const visibleWait = (): string | null => sending() ?? currentWait() ?? drafts().at(-1)?.wait ?? null;
  const draft = () => drafts().find((d) => d.wait === visibleWait());
  const earlier = () => drafts().filter((d) => d.wait !== visibleWait());
  const earlierShown = (): boolean => currentWait() === null || visibleWait() !== currentWait();
  const posted = (): boolean => postedFor() !== null && postedFor() === currentWait();
  const readOnly = (): boolean => quickReplyReadOnly(p.frozen(), sending() !== null, posted(), earlierShown());
  /** Blank text as typed stays in the editor (it is not saved), so a blank edit is no reset that clears its undo history. */
  const [blank, setBlank] = createSignal<BlankText>(null);
  const text = (): string => draft()?.text ?? (blank()?.wait === visibleWait() ? (blank()?.text ?? "") : "");
  let form: HTMLFormElement | undefined;

  const save = (wait: string, next?: ReplyDraft): void => {
    const updated = saveReplyDraft(replyDrafts, p.draftKey, wait, next);
    // Together: the editor never sees an empty value in between (an empty value is a reset).
    batch(() => {
      setBlank(blankAfterSave(blank(), wait, next));
      setDrafts(updated);
    });
    p.draftsChanged();
  };
  const edit = (wait: string, text: string): void => {
    if (!readOnly() && wait === currentWait()) save(wait, editReplyDraft(drafts(), wait, text));
  };
  const post = (): void => {
    const value = draft();
    if (value === undefined || readOnly() || value.text.trim() === "" || commentBytes(value.text) > MAX_COMMENT_BYTES) return;
    void p.write("post the reply", (busy) => setSending(busy ? value.wait : null), async () => {
      await sendQuickReply(p.controller, value, p.self, p.features);
      setPostedFor(value.wait);
      if (replyDrafts.get(p.draftKey)?.includes(value)) save(value.wait);
    }).then((ok) => {
      if (!ok) form?.querySelector<HTMLElement>('[data-testid="waiting-reply-text"]')?.focus();
    });
  };
  const status = (): string => {
    if (p.closed()) return "This question is no longer waiting on you.";
    if (p.superseded()) return "The question became a set of questions: your reply stays here, read-only. Answer them above.";
    if (posted()) return "Posted. The question clears when the update arrives.";
    if (earlierShown()) return "The question changed. Read the new question first.";
    return "Answers with a comment · Ctrl+Enter or ⌘+Enter";
  };
  // A superseded question keeps its "Dismiss"; a draft of an earlier question shows "Remove".
  const remove = (wait: string, dismiss?: Accessor<boolean>): JSX.Element => (
    <Button size="sm" testid={dismiss?.() ? "waiting-reply-dismiss" : undefined} disabled={sending() !== null} onClick={() => save(wait)}>
      {dismiss?.() ? "Dismiss" : "Remove"}
    </Button>
  );
  return (
    <>
      <For each={earlier()}>
        {(old) => (
          <div class="waiting-reply">
            <p>{redactText(old.text)}</p>
            <div class="editor-actions">{remove(old.wait)}</div>
          </div>
        )}
      </For>
      <Show when={visibleWait()} keyed>
        {(wait) => (
          <form ref={(el) => { form = el; countEdits(el); }} class="waiting-reply" data-testid="waiting-reply" onSubmit={(e) => { e.preventDefault(); post(); }}>
            <LazyRichInput
              testid="waiting-reply-text"
              label="Reply (markdown)"
              size="reply"
              readOnly={readOnly()}
              placeholder={p.asker ? `Reply to @${p.asker}` : "Reply"}
              value={text()}
              directory={p.directory}
              waitingOn={p.waitingOn}
              onInput={(value) => edit(wait, value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && (e.ctrlKey || e.metaKey) && !e.isComposing) {
                  e.preventDefault();
                  post();
                }
              }}
            />
            <div class="editor-actions">
              <span class="muted" role="status" data-testid="waiting-reply-status" data-changed={earlierShown() ? "true" : "false"}>{status()}</span>
              <span class="spacer" />
              <Show when={!earlierShown()} fallback={<Show when={draft()}>{remove(wait, p.superseded)}</Show>}>
                <CommentSize text={text()} />
                <Button variant="primary" size="sm" type="submit" testid="waiting-reply-post" disabled={readOnly() || text().trim() === "" || commentBytes(text()) > MAX_COMMENT_BYTES}>
                  {sending() !== null ? "Posting…" : "Reply"}
                </Button>
              </Show>
            </div>
          </form>
        )}
      </Show>
    </>
  );
}
