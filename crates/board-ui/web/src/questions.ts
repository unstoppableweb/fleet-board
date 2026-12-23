// Structured waits: the answer draft for a question group,
// its validation, the `answer_wait` payload, and the compact summaries the
// feed shows. Pure, so the form, the panel and the feed share one model.
import type { ResolvedWaitAnswer, WaitAnswer, WaitQuestion } from "./api/types";
import { accessLink, redactText, shownTarget } from "./safeLinks";
import { registerDraft } from "./navGuard";
import { BoardMap } from "./store/access";

/** A freeform answer's limit in bytes (UTF-8), as the daemon enforces it. */
export const MAX_WAIT_FREEFORM = 2048;

/** One question's answer as the user builds it. */
export interface QuestionDraft {
  /** Chosen option indexes, in the order picked. */
  selected: number[];
  freeform: string;
}

/** By question id: a Map, since ids are agent-written (`constructor`, `__proto__` are ids too). */
export type GroupDraft = ReadonlyMap<string, QuestionDraft>;

const EMPTY: QuestionDraft = { selected: [], freeform: "" };

/**
 * Drafts kept for the page's life, by item and group (`draftKey`): a form that unmounts (the
 * Waiting on you dropdown closing, the panel closing, a move from the list to the panel)
 * gets its draft back when it opens again, until the answers are sent.
 */
const savedDrafts = new BoardMap<GroupDraft>();
/** Registered once, with the first kept draft: a reload or closing the tab warns while any answer is kept unsent (PR #93 gate). */
let registered = false;
export const draftStore = {
  get: (key: string): GroupDraft | undefined => savedDrafts.get(key),
  /** Keeps `draft` (a form with nothing chosen or typed keeps nothing, so it warns about nothing). */
  set: (key: string, draft: GroupDraft, blank = false): void => {
    if (blank) {
      savedDrafts.delete(key);
      return;
    }
    savedDrafts.set(key, draft);
    if (!registered) {
      registered = true;
      registerDraft("an answer", () => savedDrafts.size > 0, "unload");
    }
  },
  drop: (key: string): void => void savedDrafts.delete(key),
  note: (key: string, board: string | undefined): void => savedDrafts.note(key, board),
};

/**
 * The store's key for one surface's form of an item's question group, for one agent: a
 * draft is never shown to another identity (an access link used in the same tab), and the
 * panel's and the list's forms of one group keep their own drafts (no form overwrites the
 * other's answers).
 */
export function draftKey(agent: string, surface: "panel" | "list", item: string, wait: string | undefined): string {
  return `${agent}\n${surface}\n${item}\n${wait ?? ""}`;
}

/** Whether a context reference names an attachment (`att_…`). */
export function isAttachmentRef(context: string | undefined): boolean {
  return context !== undefined && /^att_[0-9a-z]+$/.test(context);
}

/**
 * A fresh draft: nothing chosen. The recommended option is badged, never preselected, so an
 * answer is always the person's own choice, and a freeform-only answer stays possible.
 */
export function initialDraft(questions: readonly WaitQuestion[]): GroupDraft {
  const draft = new Map<string, QuestionDraft>();
  for (const q of questions) draft.set(q.id, { selected: [], freeform: "" });
  return draft;
}

/** Clears a question's choice (a single-select's radio can't be unchecked itself): freeform alone answers it. */
export function clearChoice(draft: GroupDraft, q: WaitQuestion): GroupDraft {
  const now = draft.get(q.id) ?? EMPTY;
  return new Map(draft).set(q.id, { ...now, selected: [] });
}

/** What the group's answers say, one line per question in order: the chosen labels, the freeform text. */
export function previewLines(questions: readonly WaitQuestion[], draft: GroupDraft): { header: string; text: string }[] {
  return toAnswers(questions, draft).map((answer, i) => {
    const q = questions[i] as WaitQuestion;
    const labels = (answer.selected ?? []).map((index) => q.options?.[index]?.label ?? "");
    const parts = [...labels, ...(answer.freeform !== undefined ? [`“${answer.freeform}”`] : [])];
    return { header: q.header, text: parts.length > 0 ? parts.join(" · ") : "not answered yet" };
  });
}

/** Picks an option: a single-select question replaces its choice; a multi-select one toggles it. */
export function pick(draft: GroupDraft, q: WaitQuestion, index: number, on?: boolean): GroupDraft {
  const now = draft.get(q.id) ?? EMPTY;
  const has = now.selected.includes(index);
  const want = on ?? (q.multi_select === true ? !has : true);
  let selected: number[];
  if (q.multi_select === true) selected = want ? (has ? now.selected : [...now.selected, index]) : now.selected.filter((i) => i !== index);
  else selected = want ? [index] : now.selected.filter((i) => i !== index);
  return new Map(draft).set(q.id, { ...now, selected });
}

export function setFreeform(draft: GroupDraft, q: WaitQuestion, text: string): GroupDraft {
  const now = draft.get(q.id) ?? EMPTY;
  return new Map(draft).set(q.id, { ...now, freeform: text });
}

const bytes = (text: string): number => new TextEncoder().encode(text).length;

/** Why each question can't be sent yet (by question id); empty when the group is ready. */
export function problems(questions: readonly WaitQuestion[], draft: GroupDraft): ReadonlyMap<string, string> {
  const out = new Map<string, string>();
  for (const q of questions) {
    const d = draft.get(q.id) ?? EMPTY;
    const text = d.freeform.trim();
    if (bytes(text) > MAX_WAIT_FREEFORM) out.set(q.id, "Your answer is too long (at most 2 KiB).");
    else if (d.selected.length === 0 && text === "") out.set(q.id, (q.options?.length ?? 0) > 0 ? "Pick an option or write an answer." : "Write an answer.");
  }
  return out;
}

/** The `answer_wait` answers, one per question in the group's order. */
export function toAnswers(questions: readonly WaitQuestion[], draft: GroupDraft): WaitAnswer[] {
  return questions.map((q) => {
    const d = draft.get(q.id) ?? EMPTY;
    const answer: WaitAnswer = { question_id: q.id };
    const count = q.options?.length ?? 0;
    const selected = d.selected.filter((i) => i >= 0 && i < count);
    if (selected.length > 0) answer.selected = q.multi_select === true ? selected : selected.slice(0, 1);
    const text = d.freeform.trim();
    if (text !== "") answer.freeform = text;
    return answer;
  });
}

/** A stable text of a draft, for its idempotency key (the same answers send once). */
export function draftText(questions: readonly WaitQuestion[], draft: GroupDraft): string {
  return JSON.stringify(toAnswers(questions, draft));
}

/** One answered question, compactly: its header (or id), the chosen labels and the freeform text. */
export interface AnswerLine {
  header: string;
  labels: string[];
  freeform?: string;
}

/** The feed's compact rows for a structured answer, headers from the asked group when known. */
export function answerLines(answers: readonly ResolvedWaitAnswer[], questions?: readonly WaitQuestion[]): AnswerLine[] {
  const byId = new Map((questions ?? []).map((q) => [q.id, q]));
  return answers.map((a) => ({
    header: byId.get(a.question_id)?.header ?? a.question_id,
    labels: (a.selected ?? []).map((s) => s.label),
    freeform: a.freeform,
  }));
}

/** "1 question", "3 questions". */
export function questionCount(n: number): string {
  return n === 1 ? "1 question" : `${n} questions`;
}

/**
 * A context reference the UI may link: an http(s) URL, else null (an
 * attachment id or anything else stays text). Never one that would hand an
 * access token to this daemon or holds a board-format token:
 * that one is text, redacted (`contextText`).
 */
export function contextHref(context: string | undefined): string | null {
  if (context === undefined) return null;
  if (accessLink(context) || shownTarget(context) !== context.trim()) return null;
  try {
    const url = new URL(context);
    if (url.protocol !== "http:" && url.protocol !== "https:") return null;
    // Checked again as parsed: the parser drops tabs and line breaks, which can join a token's pieces.
    return accessLink(url.href) || shownTarget(url.href) !== url.href ? null : url.href;
  } catch {
    return null;
  }
}

/** A context reference as text: agent-written, so with every sign-in token redacted. */
export function contextText(context: string): string {
  return redactText(context);
}
