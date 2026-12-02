// The feed's compact structured waits: a group asked (each
// header and question, its options inline with the recommended one marked)
// and a group answered (each header → the chosen labels · the freeform
// text, with the comment's full text behind "Show the full answer").
// Agent-written text: text nodes, or the sanitising markdown renderer, with
// no sign-in token in text or attributes (`redactText`).
import { For, Show, type JSX } from "solid-js";
import type { MentionOccurrence, ResolvedWaitAnswer, StructuredWaitAnswers, WaitQuestion } from "../api/types";
import { redactText } from "../safeLinks";
import { Markdown, type MentionNamer } from "./Markdown";
// The summaries' rules load with this lazy chunk (it loads only on a task
// that shows them); `WaitingSection` and `QuestionGroupForm` import the same stylesheet.
import "./questions.css";


/** One compact row per answer: its header (or id), the chosen labels, the freeform text (as `answerLines` in questions.ts). */
function answerLines(answers: readonly ResolvedWaitAnswer[], questions?: readonly WaitQuestion[]): { header: string; labels: string[]; freeform?: string }[] {
  const byId = new Map((questions ?? []).map((q) => [q.id, q]));
  return answers.map((a) => ({ header: byId.get(a.question_id)?.header ?? a.question_id, labels: (a.selected ?? []).map((s) => s.label), freeform: a.freeform }));
}

/** A structured wait as asked. */
export function AskedQuestions(p: { questions: readonly WaitQuestion[] }): JSX.Element {
  return (
    <ul class="qg-summary" data-testid="asked-questions">
      <For each={p.questions}>
        {(q) => (
          <li data-question={redactText(q.id)}>
            <span class="qg-summary-header">{redactText(q.header)}</span>
            <Markdown text={q.question} class="comment-body" />
            <Show when={(q.options?.length ?? 0) > 0}>
              <span class="qg-summary-detail">
                {redactText((q.options ?? []).map((o, i) => `${i + 1}. ${o.label}${q.recommended === i ? " (recommended)" : ""}`).join(" · "))}
                {q.multi_select === true ? " · pick any" : ""}
              </span>
            </Show>
          </li>
        )}
      </For>
    </ul>
  );
}

/** A structured answer comment: one compact row per question, the full text on demand. */
export function AnsweredQuestions(p: { structured: StructuredWaitAnswers; questions?: readonly WaitQuestion[]; body: string; mentions?: readonly MentionOccurrence[]; namer?: MentionNamer }): JSX.Element {
  return (
    <div data-testid="answered-questions">
      <ul class="qg-summary">
        <For each={answerLines(p.structured.answers, p.questions)}>
          {(line) => (
            <li data-testid="answered-line">
              <span class="qg-summary-header">{redactText(line.header)}</span> →{" "}
              <span class="qg-summary-detail">{redactText([...line.labels, ...(line.freeform !== undefined ? [line.freeform] : [])].join(" · ") || "—")}</span>
            </li>
          )}
        </For>
      </ul>
      <details class="qg-full">
        <summary data-testid="answered-full-toggle">Show the full answer</summary>
        <Markdown text={p.body} class="comment-body" testid="comment-body" mentions={p.mentions} namer={p.namer} />
      </details>
    </div>
  );
}
