// The item panel's "Waiting on" section (manifest feature `item.waiting`)
// and the quick reply under a question that waits on the signed-in agent.
// Only the item panel uses them, so they load with its lazy chunk
// (`lazy.tsx`); the header's "Waiting on you" stays in `Waiting.tsx`.
// Questions show as text here; the activity feed renders them as markdown.
// A structured wait shows the waited-on agent its question
// form (`QuestionGroupForm`, a lazy chunk) in place of the quick reply, and
// everyone else its questions, read-only.
import { batch, createEffect, createMemo, createSignal, For, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { countEdits, registerDraft } from "../navGuard";
import { Button } from "../ui/Button";
import { ConfirmDialog } from "../ui/ConfirmDialog";
import { errorCode } from "../api/client";
import { MAX_WAITING_QUESTION, recipientIds, type Agent, type ItemCard, type Rpc, type WaitQuestion } from "../api/types";
import { agentLabel } from "../store/agents";
import { waitClearAction, type ClearWaitTarget } from "../store/clearWait";
import type { ItemController } from "../store/itemController";
import { askQuestion, blankAfterSave, editReplyDraft, quickReplyReadOnly, saveReplyDraft, sendQuickReply, waitIdentity, type BlankText, type ReplyDraft } from "../store/quickReply";
import { questionCount, withWait } from "../store/selectedWait";
import type { Identity } from "../session";
import { ago } from "./Inbox";
import type { MentionDirectory } from "./MentionField";
import type { PresenceUi } from "./Presence";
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
const AskMemberPicker = lazyPanel(() => import("./properties/MemberPicker").then((m) => m.BoardMemberPicker), "the member picker");
const QuestionForm = lazyPanel<QuestionGroupFormProps>(() => import("./QuestionGroupForm").then((m) => m.default), "the questions");

// The quick replies' texts are kept for the page's life (`replyDrafts`), wherever the viewer goes, so a
// move or a session switch asks nothing; a reload or closing the tab warns while any is kept, also after
// its section unmounted, as for thread replies and structured answers (`registerDraft(…, "unload")`).
registerDraft("a reply", () => replyDrafts.size > 0, "unload");

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

/** The daemon's refusal of an ask, worded inline; undefined for errors the panel's notice reports. */
function askRefusal(error: unknown): string | undefined {
  const code = errorCode(error);
  if (code === "invalid_request" || code === "not_found") return error instanceof Error ? error.message : "The question could not be asked.";
  return undefined;
}

/**
 * The item panel's "Waiting on" section. Writes follow the panel's rules.
 *
 * Not signed in (`account` other than `signed-in`), it is read-only: the
 * wait alone, if there is one, with who can answer it, and no Ask, Clear or
 * reply.
 */
export type WaitingProps = {
  controller: ItemController;
  retry: () => void;
  track: () => void;
  write: Write;
  beginWrite: () => () => void;
  agents: Accessor<Agent[] | undefined>;
  rpc: Rpc;
  presence?: PresenceUi | null;
  self: string | null;
  account: Identity;
  readOnly?: boolean;
  forceClear: boolean;
  now: Accessor<number>;
  directory?: MentionDirectory;
  /** Opens one of the item's attachments in the panel's preview (a question's context); false when not found. */
  openAttachment?: (id: string) => boolean;
  features?: readonly string[];
};

export function WaitingSection(props: { panel: WaitingProps; startAsking: boolean }): JSX.Element {
  const p = props.panel;
  const [busy, setBusy] = createSignal(false);
  const [clearConfirm, setClearConfirm] = createSignal<{ key: string; asker?: string; recipient?: string; apply: () => void }>();
  const clearTitle = () => {
    const pending = clearConfirm();
    return redactText(pending?.asker && pending.recipient
      ? `Clear @${pending.asker}'s question to @${pending.recipient}?`
      : "Clear this question?");
  };
  const [asking, setAsking] = createSignal(props.startAsking);
  const [replaceWait, setReplaceWait] = createSignal<string>();
  const multi = p.features?.includes("wait.multi");
  const [redirect, setRedirect] = createSignal<string>();
  const [receipt, setReceipt] = createSignal<{ id: string; text: string }>();
  const [agent, setAgent] = createSignal("");
  const [pickerOpen, setPickerOpen] = createSignal(false);
  let recipientButton: HTMLButtonElement | undefined;
  let questionField: HTMLTextAreaElement | undefined;
  const [question, setQuestion] = createSignal("");
  const [refused, setRefused] = createSignal<string | null>(null);
  // A question typed in the open Ask form asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a question to ask", () => asking() && question().trim() !== ""));
  const item = (): ItemCard | null => {
    p.track();
    return p.controller.store.card;
  };
  const rows = createMemo(() => {
    const current = item();
    if (!current?.waiting_on) return [];
    if (!multi || !current.waits) return [current];
    return current.waits.map((wait) => withWait(current, wait, p.controller.store.activeWaits))
      .sort((left, right) => Number(right.waiting_on?.id === p.self) - Number(left.waiting_on?.id === p.self));
  });
  const byKey = (key: string) => rows().find((row) => waitIdentity(row) === key);
  const card = () => rows().find((row) => row.waiting_on?.id === p.self);
  const own = createMemo(() => rows().filter((row) => row.waiting_by?.id === p.self));
  const resetConfirmation = () => {
    if (multi) setReplaceWait(undefined);
    setRefused(null);
  };
  const begin = (key?: string) => {
    setReplaceWait(multi ? undefined : item()?.wait_id);
    setRedirect(key);
    setReceipt(undefined);
    setRefused(null);
    setAsking(true);
  };
  const frozen = (): boolean => {
    p.track();
    return p.controller.reloading;
  };
  /** Which question waits: a re-ask (even of the same agent) is another one. */
  const waitId = (): string => waitIdentity(card());
  const candidates = createMemo(() => {
    const taken = new Set(multi ? rows().filter((row) => redirect() || row.waiting_by?.id !== p.self).map((row) => row.waiting_on?.id) : []);
    return (p.agents() ?? []).filter((entry) => entry.state === "active" && entry.id !== p.self && !taken.has(entry.id));
  });
  const recipient = () => candidates().find((candidate) => candidate.id === agent());
  const selected = () => recipient() !== undefined;
  createEffect(() => {
    if (agent() && !selected()) {
      setAgent("");
      resetConfirmation();
    }
  });
  const canAsk = () => !busy() && !frozen() && !!question().trim() && selected();
  const ask = (e: SubmitEvent): void => {
    e.preventDefault();
    const text = question().trim();
    if (!canAsk()) return;
    if (commentBytes(text) > MAX_WAITING_QUESTION) {
      setRefused("The question is too long (at most 2 KiB).");
      return;
    }
    void p.write("ask the question", setBusy, async () => {
      try {
        const expected = replaceWait();
        const before = rows();
        resetConfirmation();
        const changed = await askQuestion(p.controller, agent(), text, expected, multi && p.self ? { self: p.self, redirect: redirect() } : undefined);
        const previous = (id: string) => {
          const old = before.find((row) => row.wait_id === id || waitIdentity(row) === id);
          return [`@${old?.waiting_on?.name}`, old?.waiting_question].filter(Boolean).join(": ");
        };
        if (typeof changed === "string") {
          setReplaceWait(changed);
          setRefused(`This replaces your question to ${previous(changed)}`);
          return;
        }
        if (changed) setReceipt({ id: changed.wait_id, text: `Replaced the question to ${previous(changed.wait_id)}` });
      } catch (error) {
        if (multi && errorCode(error) === "conflict") await p.controller.repull();
        const why = askRefusal(error);
        if (why === undefined) throw error;
        setRefused(why);
        return;
      }
      setQuestion("");
      setAgent("");
      setPickerOpen(false);
      setAsking(false);
    });
  };
  const clear = (target: ClearWaitTarget, verb: "clear" | "withdraw" = "clear"): void => {
    if (busy() || readOnly()) return;
    resetConfirmation();
    void p.write(`${verb} the question`, setBusy, () => p.controller.clearWaiting(target));
  };
  const readOnly = (): boolean => p.readOnly === true || p.account !== "signed-in" || p.self === null;
  createEffect(() => {
    const pending = clearConfirm();
    if (!pending || (p.forceClear && !readOnly() && byKey(pending.key))) return;
    setClearConfirm(undefined);
    setRefused(p.forceClear && !readOnly() ? "The question changed or ended, so it was not cleared." : "Board membership changed, so the question was not cleared.");
  });
  const questions = (): WaitQuestion[] | undefined => card()?.waiting_questions?.length ? card()?.waiting_questions : undefined;
  const mineToAnswer = (): boolean => !readOnly() && !!card();
  // The structured wait whose form is shown. It is held after the wait leaves the card,
  // so a viewer whose wait another tab answered (or the asker replaced or cleared) reads
  // why its form closed instead of losing the form mid-answer.
  const [held, setHeld] = createSignal<Held | null>(null);
  // A group the asker replaced while its form was open: kept, closed and read-only, so a
  // drafted answer is never lost; the new group's form shows below it until dismissed.
  const [replaced, setReplaced] = createSignal<readonly { held: Held; why: string }[]>([]);
  const [answered, setAnswered] = createSignal<string | null>(null);
  const formsKey = (): string => `${p.self ?? ""}\n${item()?.id ?? ""}`;
  // Restored once the item is known (before the effect below adopts the card's group), then
  // written back on every change.
  let restored = false;
  createEffect(() => {
    if (restored || item()?.id === undefined || p.self === null) return;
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
    if (c && !c.question_count && questions() === undefined) return "The questions were replaced by a plain question.";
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
    return !readOnly() && (replyDrafts.has(formsKey()) || (mineToAnswer() && !card()?.question_count && questions() === undefined));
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
    <Show when={!readOnly() || rows().length}>
    <section class="item-section" aria-labelledby="item-waiting-head" data-testid="waiting-section" data-waiting={rows().length ? "true" : "false"}>
      <div class="section-head">
        <h3 id="item-waiting-head">Waiting on</h3>
        <span class="spacer" />
        <Show when={!asking() && !readOnly()}>
          <Button variant="secondary" size="sm" testid="waiting-ask" disabled={frozen()} onClick={() => begin()}>
            {!multi && rows().length ? "Ask someone else…" : "Ask…"}
          </Button>
        </Show>
      </div>
      <ConfirmDialog open={!!clearConfirm()} title={clearTitle()} action="Clear"
        onCancel={() => setClearConfirm(undefined)} onConfirm={() => {
          const pending = clearConfirm();
          setClearConfirm(undefined);
          pending?.apply();
        }}>
        {redactText(clearConfirm()?.asker ? `@${clearConfirm()?.asker} will not receive an answer.` : "The question will close without an answer.")}
      </ConfirmDialog>
      {/* Not waiting: the heading and "Ask…" alone, one quiet line. */}
      <For each={rows().map(waitIdentity)}>
        {(key) => {
          const row = () => byKey(key);
          const on = () => row()?.waiting_on;
          const questions = () => row()?.waiting_questions;
          const count = () => row()?.question_count ?? questions()?.length ?? 0;
          const mine = () => on()?.id === p.self;
          const clearAction = () => waitClearAction(row(), p.self, p.features, clear,
            p.forceClear ? (apply) => setClearConfirm({ key, asker: row()?.waiting_by?.name, recipient: on()?.name, apply }) : undefined);
          return (
          <div class="waiting-block" data-testid="waiting-block" data-agent={on()?.id} data-wait={row()?.wait_id}>
            <p class="waiting-who">
              Waiting on <strong data-testid="waiting-on">{redactText(`@${on()?.name}`)}</strong>
              <span class="muted">
                {" "}
                <Show when={row()?.waiting_by}>{(by) => redactText(`· asked by @${by().name}`)}</Show>
                <Show when={row()?.waiting_since}>{(since) => ` · ${ago(since(), p.now())}`}</Show>
              </span>
            </p>
            {/* Agent-written: a text node, never HTML or markdown, with access links redacted. A structured wait shows its
                questions instead: as the form to the agent it waits on, read-only to everyone else. */}
            <Show
              when={questions()}
              fallback={
                <p class="waiting-text" data-testid="waiting-text">
                  {!count() ? redactText(row()?.waiting_question ?? "") : p.controller.settledWaits?.some((wait) => waitIdentity(wait) === key) ? <>
                    The question could not be loaded. <Button size="sm" onClick={() => p.controller.retryQuestions(p.retry)}>Try again</Button>
                  </> : questionCount(count())}
                </p>
              }
            >
              {(q) => (
                <Show when={readOnly() || !mine()}>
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
                    {redactText(p.account === "reconnecting" ? "Reconnecting…" : `Sign in as @${on()?.name} to answer.`)}
                  </p>
                </Show>
              }
            >
              <div class="editor-actions">
                <span class="muted">
                  {redactText(count() ? `${questionCount(count())} for @${on()?.name}` : `A comment by @${on()?.name} clears this question.`)}
                </span>
                <span class="spacer" />
                <Show when={multi && p.features?.includes("wait.guard") && !asking() && own().length === 1 && own()[0] === row()}>
                  <Button size="sm" testid="waiting-redirect" disabled={busy() || frozen()} onClick={() => begin(key)}>Redirect…</Button>
                </Show>
                <Show when={clearAction()}>
                  {(action) => <Button variant="secondary" size="sm" testid="waiting-clear" disabled={busy() || frozen()}
                    aria-haspopup={action().label === "Clear…" ? "dialog" : undefined}
                    aria-label={redactText(`${action().label === "Withdraw" ? "Withdraw" : "Clear"} the question to @${on()?.name}${action().label === "Clear…" ? "…" : ""}`)}
                    onClick={() => action().run()}>{action().label}</Button>}
                </Show>
              </div>
            </Show>
          </div>
          );
        }}
      </For>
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
                waitingOn={() => recipientIds(item())}
                // `draftKey(agent, "panel", item, wait)` in questions.ts, spelled out here.
                storeKey={`${p.self ?? ""}\npanel\n${item()?.id ?? ""}\n${h.waitId ?? ""}`}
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
            waitingOn={() => recipientIds(item())}
            draftKey={key}
            superseded={() => !!card()?.question_count || questions() !== undefined}
            closed={() => !mineToAnswer()}
            draftsChanged={() => setDraftTick((tick) => tick + 1)}
            features={p.features}
          />
        )}
      </Show>
      <Show when={asking() && !readOnly()}>
        <form ref={countEdits} class="waiting-form" data-testid="waiting-form" onSubmit={ask}>
          <Show when={redirect()}>{(key) => <p class="waiting-text">{redactText(`Redirect: ${byKey(key())?.waiting_question ?? "Question changed"}`)}</p>}</Show>
          <Button class="waiting-recipient" size="sm" ref={(el) => (recipientButton = el)} testid="waiting-agent"
            aria-haspopup="menu" aria-expanded={pickerOpen()} disabled={p.agents() === undefined || busy() || frozen()}
            onClick={() => setPickerOpen(!pickerOpen())}>
            <span>{recipient() ? `Ask whom: ${agentLabel(recipient()!)}` : "Ask whom…"}</span>
          </Button>
          <Show when={pickerOpen() && item()?.board_id} keyed>
            {(boardId) => <AskMemberPicker open label="Ask whom" testid="waiting-agent-menu" optionTestid="waiting-agent-option"
              scope={{ rpc: p.rpc, boardId }} agents={candidates()} ready={p.agents() !== undefined}
              self={p.self} selected={agent() ? [agent()] : []} presence={p.presence}
              anchor={() => recipientButton} returnFocus={() => recipientButton} onOpenChange={setPickerOpen}
              onPick={(id) => {
                if (id === null || !candidates().some((candidate) => candidate.id === id)) return;
                resetConfirmation();
                setAgent(id);
                queueMicrotask(() => {
                  if (document.activeElement === recipientButton) questionField?.focus();
                });
              }} />}
          </Show>
          <textarea
            ref={(el) => (questionField = el)}
            class="editor"
            data-testid="waiting-question-input"
            aria-label="Question (plain text, at most 2 KiB)"
            placeholder="What do you need from them?"
            rows={3}
            maxLength={MAX_WAITING_QUESTION}
            value={question()}
            onInput={(e) => {
              resetConfirmation();
              setQuestion(e.currentTarget.value);
            }}
          />
          <div class="editor-actions">
            <span class="muted">They are notified and see it in "Waiting on you".</span>
            <span class="spacer" />
            <Button variant="secondary" size="sm" testid="waiting-cancel" disabled={busy()} onClick={() => {
                setAsking(false);
                setPickerOpen(false);
                setRefused(null);
              }}>
              Cancel
            </Button>
            <Button variant="primary" size="sm" type="submit" testid="waiting-submit" disabled={!canAsk()}>
              {busy() ? "Asking…" : redirect() ? "Redirect" : multi && replaceWait() ? "Replace" : "Ask"}
            </Button>
          </div>
        </form>
      </Show>
      <Show when={receipt()}>{(result) => <p class="waiting-text" role="status" data-wait={result().id} data-testid="waiting-replaced">{redactText(result().text)}</p>}</Show>
      <Show when={refused()}>
        {(message) => (
          <p class={multi && replaceWait() ? "waiting-text" : "notice error pr-invalid"} role="alert" data-testid="waiting-error">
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
  waitingOn: () => string[];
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
