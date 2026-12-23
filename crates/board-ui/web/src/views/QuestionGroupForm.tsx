// The structured-wait form (the fleet GUI's question card,
// at Linear's density): one card per question (the header as a badge, the
// prompt in markdown, its options as radios or checkboxes with descriptions,
// the recommended one badged and preselected, and a freeform answer on the
// shared rich input), and one Submit for the group (`answer_wait`). Loaded
// lazily by its hosts (`WaitingSection`, `WaitingList`), only where a wait
// with questions shows.
//
// Keyboard: Tab moves between questions; the arrows move within a question's
// options (native for radios; roving for checkboxes); Space toggles;
// Ctrl or Cmd+Enter submits from anywhere in the form. Agent-written text
// (headers, prompts, labels, descriptions, context, question ids) is text or
// sanitised markdown, never HTML, and shows no sign-in token in text or
// attributes (`redactText`); a context link that would carry
// one is text.
import { createSignal, For, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { errorCode, errorReason, newIdempotencyKey } from "../api/client";
import type { WaitAnswer, WaitQuestion } from "../api/types";
import { countEdits, registerDraft } from "../navGuard";
import { clearChoice, contextHref, contextText, draftStore, draftText, initialDraft, isAttachmentRef, pick, previewLines, problems, questionCount, setFreeform, toAnswers, type GroupDraft } from "../questions";
import { redactText } from "../safeLinks";
import { onBoardEnd } from "../store/onBoardEnd";
import { Button } from "../ui/Button";
import { uid } from "../ui/ids";
import { Markdown } from "./Markdown";
import type { MentionDirectory } from "./MentionField";
import { lazyPanel } from "./lazy";
import type { RichInputProps } from "./RichInput";
// The form's stylesheet loads with this chunk (per-chunk CSS; `lazyPanel` waits for it).
import "./questions.css";

export interface QuestionGroupFormProps {
  questions: readonly WaitQuestion[];
  /**
   * The group's id: a replaced group (another id) is another form. Answers are sent only with
   * the id this form rendered (the server's guard against answering a newer group): without
   * one, Submit stays disabled.
   */
  waitId: string | undefined;
  /** Who asked, for the heading. */
  asker?: string;
  /** Sends the answers with an idempotency key; resolves once written, throws on a refusal. */
  submit: (answers: WaitAnswer[], key: string) => Promise<void>;
  /** Keeps the item pane open through the answer and its inline result. */
  beginWrite?: () => () => void;
  /**
   * Why the form is closed, when the wait was answered, cleared or replaced
   * meanwhile ("Answered by @x"); null while it can be answered.
   */
  closed: Accessor<string | null>;
  compactClosed?: boolean;
  directory?: MentionDirectory;
  waitingOn?: Accessor<string | undefined>;
  /** Where the draft is kept while the form is closed (`draftKey(item, wait)`): it outlives the form. */
  storeKey?: string;
  /** The item's board: a known loss of it drops the kept draft. */
  board?: string;
  /** Opens an attachment named as a question's context (the panel's preview); false when it isn't found. */
  openAttachment?: (id: string) => boolean;
  /** Told whether the draft holds anything the user typed or picked beyond the defaults. */
  onDraft?: (typed: boolean) => void;
  testid?: string;
}

/** Shown instead of sending when the card carries no `wait_id` for the questions on screen. */
export const NO_WAIT_ID = "These questions have no wait id, so they can't be answered here. Reload the page.";

/** The shared rich input, loaded here by this chunk's own dynamic import (sharing `richInputLazy` with the panel would add a chunk name to the entry's preload map). */
const AnswerBox = lazyPanel<RichInputProps>(() => import("./RichInput").then((m) => m.default), "the answer box");

/**
 * One idempotency key per draft (as `DraftKey`, kept here so this chunk shares no module with
 * the panel's): the same draft resent reuses it; another draft, or any after a send, gets a
 * fresh one. By `storeKey`, for the page's life, so a retry after the form was closed and
 * opened again resends the same key.
 */
class AnswerKey {
  /** The item's board, for `onBoardEnd`. */
  board: string | undefined;
  private current: { draft: string; key: string } | null = null;
  for(draft: string): string {
    if (this.current?.draft !== draft) this.current = { draft, key: newIdempotencyKey() };
    return this.current.key;
  }
  settle(): void {
    this.current = null;
  }
}
const draftKeys = new Map<string, AnswerKey>();
onBoardEnd(draftKeys, (keys) => keys.board, (_keys, key) => draftStore.drop(key));

export function dropDraft(key: string): void {
  draftStore.drop(key);
  draftKeys.delete(key);
}

export default function QuestionGroupForm(p: QuestionGroupFormProps): JSX.Element {
  const base = uid("qg");
  const [draft, setDraft] = createSignal<GroupDraft>((p.storeKey !== undefined ? draftStore.get(p.storeKey) : undefined) ?? initialDraft(p.questions));
  const [missing, setMissing] = createSignal<string | null>(null);
  queueMicrotask(() => p.onDraft?.(draftText(p.questions, draft()) !== draftText(p.questions, initialDraft(p.questions))));
  const [shown, setShown] = createSignal<ReadonlyMap<string, string>>(new Map());
  const [busy, setBusy] = createSignal(false);
  const [sent, setSent] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [refusedAsCleared, setRefusedAsCleared] = createSignal(false);
  // The idempotency key goes with the kept draft: a retry after the form was closed and opened
  // again (a lost reply) resends the same key.
  const keys = p.storeKey !== undefined ? (draftKeys.get(p.storeKey) ?? new AnswerKey()) : new AnswerKey();
  if (p.storeKey !== undefined) {
    draftKeys.set(p.storeKey, keys);
    keys.board = p.board;
  }
  let form: HTMLFormElement | undefined;

  const closed = (): string | null => p.closed() ?? (refusedAsCleared() ? "This wait was already answered or replaced." : null);
  const locked = (): boolean => busy() || sent() || closed() !== null;
  /** No group id to send: answering would not be pinned to the questions shown, so it is never sent. */
  const unpinned = (): boolean => p.waitId === undefined;
  const fresh = draftText(p.questions, initialDraft(p.questions));
  const showFields = (): boolean => !p.compactClosed || closed() === null || draftText(p.questions, draft()) !== fresh;
  // A kept draft (a store key) is the store's, for the page's life: a reload warns (`questions.ts`).
  // A form with no key loses its draft when it closes: it asks before a move or a switch, as an editor does.
  if (p.storeKey === undefined) onCleanup(registerDraft("an answer", () => !sent() && draftText(p.questions, draft()) !== fresh));
  const update = (next: GroupDraft): void => {
    setDraft(next);
    const blank = draftText(p.questions, next) === fresh;
    if (p.storeKey !== undefined) draftStore.set(p.storeKey, next, blank);
    p.onDraft?.(!blank);
    setError(null);
    // A shown message goes once its question is answered.
    if (shown().size > 0) setShown(problems(p.questions, next));
  };

  const send = (): void => {
    if (locked() || unpinned()) return;
    const found = problems(p.questions, draft());
    setShown(found);
    const first = p.questions.findIndex((q) => found.has(q.id));
    if (first >= 0) {
      // Its first option, else its editor (`contenteditable` is "plaintext-only" where supported).
      // Found by position: a question's id is agent-written, so its `data-question` is redacted.
      const card = form?.querySelectorAll<HTMLElement>("fieldset.qg-card")[first];
      card?.querySelector<HTMLElement>(`input, [contenteditable]:not([contenteditable="false"])`)?.focus();
      return;
    }
    const answers = toAnswers(p.questions, draft());
    // One key per draft of this group: a retry after a lost reply replays it.
    const key = keys.for(`${p.waitId ?? ""}\n${draftText(p.questions, draft())}`);
    setBusy(true);
    setError(null);
    const done = p.beginWrite?.();
    p.submit(answers, key).then(
      () => {
        keys.settle();
        if (p.storeKey !== undefined) dropDraft(p.storeKey);
        setBusy(false);
        setSent(true);
      },
      (err: unknown) => {
        setBusy(false);
        if (errorCode(err) === "conflict" && errorReason(err) === "wait_cleared") {
          setRefusedAsCleared(true);
          return;
        }
        setError(err instanceof Error && err.message !== "" ? redactText(`Could not send the answers: ${err.message}`) : "Could not send the answers.");
      },
    ).finally(done);
  };

  const fields = (): JSX.Element => (
    <>
      <p class="qg-lead">
        <Show when={p.asker} fallback={`${questionCount(p.questions.length)} for you`}>
          {(asker) => redactText(`@${asker()} asks you ${questionCount(p.questions.length)}`)}
        </Show>
      </p>
      {"\n\n"}
      <For each={p.questions}>
        {(q, at) => {
          const name = `${base}-${at()}`;
          const errorId = `${name}-error`;
          const options = (): number => q.options?.length ?? 0;
          const chosen = (index: number): boolean => draft().get(q.id)?.selected.includes(index) ?? false;
          // Checkboxes have no native arrow keys: the group roves its focus.
          const rove = (e: KeyboardEvent): void => {
            if (q.multi_select !== true) return;
            const step = e.key === "ArrowDown" || e.key === "ArrowRight" ? 1 : e.key === "ArrowUp" || e.key === "ArrowLeft" ? -1 : 0;
            if (step === 0 || !(e.currentTarget instanceof HTMLElement)) return;
            const boxes = [...e.currentTarget.querySelectorAll<HTMLInputElement>("input[type=checkbox]")];
            const now = boxes.indexOf(document.activeElement as HTMLInputElement);
            if (now < 0) return;
            e.preventDefault();
            boxes[(now + step + boxes.length) % boxes.length]?.focus();
          };
          return (
            <fieldset class="qg-card" data-testid="question" data-question={redactText(q.id)} aria-invalid={shown().has(q.id) ? true : undefined} aria-describedby={shown().has(q.id) ? errorId : undefined} disabled={locked()}>
              <legend class="qg-legend">
                {/* The kit Badge's look, from this chunk's own stylesheet (`questions.css`). */}
                <span class="qg-badge">{redactText(q.header)}</span>
                {" · "}
                <span class="qg-count">
                  {at() + 1} of {p.questions.length}
                </span>
              </legend>
              {"\n\n"}
              <Markdown text={q.question} class="qg-prompt" testid="question-prompt" />
              {"\n\n"}
              <Show when={q.context}>
                {(context) => (
                  <p class="qg-context">
                    Context:{" "}
                    <Show
                      when={contextHref(context())}
                      fallback={
                        <Show when={isAttachmentRef(context()) && p.openAttachment} fallback={<span>{isAttachmentRef(context()) ? `an attachment (${context()}): open the task to see it` : contextText(context())}</span>}>
                          {(open) => (
                            <>
                              <button type="button" class="qg-link" data-testid="question-context-attachment" onClick={() => setMissing(open()(context()) ? null : context())}>
                                View the attachment
                              </button>
                              <Show when={missing() === context()}>
                                <span class="qg-error"> It is not among this task's attachments.</span>
                              </Show>
                            </>
                          )}
                        </Show>
                      }
                    >
                      {(href) => (
                        <a href={href()} target="_blank" rel="noopener noreferrer">
                          {contextText(context())}
                        </a>
                      )}
                    </Show>
                  </p>
                )}
              </Show>
              {"\n\n"}
              <Show when={options() > 0}>
                <div class="qg-options" role={q.multi_select === true ? "group" : "radiogroup"} aria-label={redactText(q.header)} onKeyDown={rove}>
                  <For each={q.options}>
                    {(option, index) => (
                      <label class="qg-option" data-testid="question-option" data-checked={chosen(index()) ? "true" : "false"}>
                        <input
                          type={q.multi_select === true ? "checkbox" : "radio"}
                          name={name}
                          checked={chosen(index())}
                          onChange={(e) => update(pick(draft(), q, index(), e.currentTarget.checked))}
                        />
                        <span class="qg-option-text">
                          <span class="qg-option-label">
                            {redactText(option.label)}
                            <Show when={q.recommended === index()}>
                              {" · "}
                              <span class="qg-badge" data-tone="info">
                                Recommended
                              </span>
                            </Show>
                          </span>
                          {/* Preserve the field boundary in the joined text. */}
                          <Show when={option.description}>{(d) => <>{"\n\n"}<span class="qg-option-description">{redactText(d())}</span></>}</Show>
                          {"\n\n"}
                        </span>
                      </label>
                    )}
                  </For>
                </div>
                <Show when={q.multi_select !== true && (draft().get(q.id)?.selected.length ?? 0) > 0}>
                  <button type="button" class="qg-link" data-testid="question-clear-choice" onClick={() => update(clearChoice(draft(), q))}>
                    Clear choice
                  </button>
                </Show>
              </Show>
              <div class="qg-freeform" data-testid="question-freeform">
                <AnswerBox
                  testid="question-freeform-text"
                  label={redactText(options() > 0 ? `${q.header}: something else (markdown)` : `${q.header}: your answer (markdown)`)}
                  size="reply"
                  readOnly={locked()}
                  placeholder={options() > 0 ? "Something else, or more detail (optional)…" : "Your answer…"}
                  value={draft().get(q.id)?.freeform ?? ""}
                  directory={p.directory}
                  waitingOn={p.waitingOn}
                  onInput={(value) => update(setFreeform(draft(), q, value))}
                />
              </div>
              <Show when={shown().get(q.id)}>
                {(message) => (
                  <p class="qg-error" id={errorId} data-testid="question-error">
                    {message()}
                  </p>
                )}
              </Show>
              {"\n\n"}
            </fieldset>
          );
        }}
      </For>
      {/* What Submit sends, live: an agent acts on exactly this. */}
      <div class="qg-preview" data-testid="question-form-preview">
        <p class="qg-lead">What will be sent</p>
        <ul class="qg-summary">
          <For each={previewLines(p.questions, draft())}>
            {(line) => (
              <li data-testid="question-form-preview-line">
                <span class="qg-summary-header">{redactText(line.header)}</span> → <span class="qg-summary-detail">{redactText(line.text)}</span>
                {"\n\n"}
              </li>
            )}
          </For>
        </ul>
      </div>
      <Show when={error()}>
        {(message) => (
          <p class="qg-error" role="alert" data-testid="question-form-error">
            {redactText(message())}
          </p>
        )}
      </Show>
    </>
  );

  return (
    <form
      ref={(el) => countEdits((form = el))}
      class="qg"
      data-testid={p.testid ?? "question-form"}
      data-state={closed() !== null ? "closed" : sent() ? "sent" : "open"}
      aria-busy={busy() ? true : undefined}
      onSubmit={(e) => {
        e.preventDefault();
        send();
      }}
      onKeyDown={(e) => {
        if (e.key !== "Enter" || e.isComposing) return;
        if (e.ctrlKey || e.metaKey) {
          e.preventDefault();
          send();
          return;
        }
        // A plain Enter on an option never sends the group (the browser's implicit submission
        // would): only Ctrl or Cmd+Enter, or the Submit button, sends (docs/design/forms.md).
        if (e.target instanceof HTMLInputElement && (e.target.type === "radio" || e.target.type === "checkbox")) e.preventDefault();
      }}
    >
      <Show when={showFields()}>{fields()}</Show>
      <div class="qg-actions">
        {"\n\n"}
        <span class="qg-status" role="status" data-testid="question-form-status">
          {redactText(closed() ?? (unpinned() ? NO_WAIT_ID : sent() ? "Sent. The wait clears when the update arrives." : "Answers all at once · Ctrl+Enter or ⌘+Enter"))}
        </span>
        <Show when={showFields()}>
          <Button type="submit" variant="primary" size="sm" busy={busy()} disabled={sent() || closed() !== null || unpinned()} testid="question-form-submit">
            {busy() ? "Sending…" : "Submit answers"}
          </Button>
        </Show>
      </div>
    </form>
  );
}
