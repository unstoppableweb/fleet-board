// @mentions on the client (phase 15): the daemon parses and resolves them and
// returns occurrences with UTF-8 byte offsets into the stored text. This
// module turns those into string indexes once, keeps only the spans that
// still read as `@name` for their agent in the text at hand, and holds the
// small pure helpers of the `@` autocomplete. Framework-agnostic; no DOM.
import type { AgentRef, MentionOccurrence } from "./api/types";
import { redactParts } from "./safeLinks";

/** A mention as string indexes into the text it was checked against: `text.slice(start, end)` is `@name`. */
export interface MentionSpan {
  start: number;
  end: number;
  agent: AgentRef;
}

/** The agent name grammar (`board-core` `AgentName`): lowercase ASCII, 1–64 characters. */
const NAME = /^[a-z0-9][a-z0-9._-]{0,63}$/;
/** An agent id, as the daemon writes it (only ever used as a data attribute). */
const AGENT_ID = /^agt_[0-9A-Za-z]{1,64}$/;
/** Characters of a name run in text (any case: the daemon matches names case-insensitively). */
export const NAME_CHAR = /[A-Za-z0-9._-]/;
/**
 * What may not stand right before a mention's `@`: the daemon's `char::is_alphanumeric`
 * (Unicode Alphabetic, which also holds the combining vowel signs of Thai and Indic scripts,
 * or Numeric), and `_`, `.`, `-`, `@`.
 */
export const NOT_BEFORE = /[\p{Alphabetic}\p{N}_.\-@]/u;

export function isAgentName(name: string): boolean {
  return NAME.test(name);
}

export function isAgentId(id: string): boolean {
  return AGENT_ID.test(id);
}

/**
 * The string index of each requested UTF-8 byte offset of `text`, counted as
 * `TextEncoder` encodes it (a lone surrogate as U+FFFD, 3 bytes); an offset
 * inside a character (or past the end) is absent. One pass over the text,
 * however many offsets.
 */
export function byteOffsetsToIndexes(text: string, offsets: Iterable<number>): Map<number, number> {
  const wanted = new Set(offsets);
  const out = new Map<number, number>();
  if (wanted.has(0)) out.set(0, 0);
  let bytes = 0;
  let i = 0;
  for (const ch of text) {
    const cp = ch.codePointAt(0) ?? 0;
    bytes += cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
    i += ch.length;
    if (wanted.has(bytes)) out.set(bytes, i);
  }
  return out;
}

/** The whole character before index `i` (a surrogate pair is one letter). */
export function charBefore(text: string, i: number): string {
  const low = text.charCodeAt(i - 1);
  const high = text.charCodeAt(i - 2);
  return low >= 0xdc00 && low <= 0xdfff && high >= 0xd800 && high <= 0xdbff ? text.slice(i - 2, i) : text.slice(i - 1, i);
}

/**
 * Whether `text.slice(start, end)` is a mention of `name` as the daemon parses
 * one: `@` plus the name (any case), at the start or after a character that
 * is not a letter, digit, `_`, `.`, `-` or `@`, and not followed by more of
 * the name run than trailing `.` and `-` (which the parser trims).
 */
export function isMentionAt(text: string, start: number, end: number, name: string): boolean {
  if (start < 0 || end > text.length || end - start !== name.length + 1) return false;
  if (text[start] !== "@" || text.slice(start + 1, end).toLowerCase() !== name) return false;
  if (start > 0 && NOT_BEFORE.test(charBefore(text, start))) return false;
  for (let k = end; k < text.length && NAME_CHAR.test(text[k] ?? ""); k += 1) {
    const c = text[k];
    if (c !== "." && c !== "-") return false;
  }
  return true;
}

/**
 * The occurrences that still read as `@name` in `text`, as string indexes,
 * sorted and non-overlapping. Malformed ones (offsets off a character
 * boundary or past the end, a span that no longer matches its agent, an
 * invalid name or id) are dropped: that text renders plain.
 */
export function mentionSpans(text: string, occurrences: readonly MentionOccurrence[] | undefined): MentionSpan[] {
  if (!occurrences || occurrences.length === 0 || text === "") return [];
  const valid = occurrences.filter(
    (o) =>
      typeof o === "object" && o !== null && Number.isSafeInteger(o.start) && Number.isSafeInteger(o.len) && o.start >= 0 && o.len > 1
      && typeof o.agent?.id === "string" && typeof o.agent.name === "string" && isAgentName(o.agent.name) && isAgentId(o.agent.id),
  );
  if (valid.length === 0) return [];
  const indexes = byteOffsetsToIndexes(text, valid.flatMap((o) => [o.start, o.start + o.len]));
  const spans: MentionSpan[] = [];
  for (const o of valid) {
    const start = indexes.get(o.start);
    const end = indexes.get(o.start + o.len);
    if (start === undefined || end === undefined || !isMentionAt(text, start, end, o.agent.name)) continue;
    spans.push({ start, end, agent: { id: o.agent.id, name: o.agent.name } });
  }
  spans.sort((a, b) => a.start - b.start);
  const out: MentionSpan[] = [];
  for (const span of spans) if (out.length === 0 || span.start >= (out[out.length - 1] as MentionSpan).end) out.push(span);
  return out;
}

/**
 * A title with its mentions, as the page shows it: the text between the
 * mentions, and each mention's label (`label`), redacted joined, as the
 * page shows them (gate G2: a label can complete a token).
 */
export function titleParts(text: string, spans: readonly MentionSpan[], label: (agent: AgentRef) => string): Array<string | { agent: AgentRef; label: string }> {
  const parts: string[] = [];
  let at = 0;
  for (const span of spans) {
    parts.push(text.slice(at, span.start), label(span.agent));
    at = span.end;
  }
  parts.push(text.slice(at));
  const shown = redactParts(parts);
  return shown.map((part, i) => (i % 2 === 0 ? part : { agent: (spans[(i - 1) / 2] as MentionSpan).agent, label: part }));
}
