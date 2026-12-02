// The rich comment input's model: the text as a list of
// segments, plain text or a mention chip, and the pure operations the
// editor (`views/RichInput.tsx`) applies to it: serializing to the stored
// text, parsing stored or pasted text back into chips, the `@` query at the
// caret, picking, pasting and deleting a chip whole. Framework-agnostic, no
// DOM; only the lazily loaded editor imports it.
//
// A chip is stored as `@handle`, the same text a typed mention is, so the
// daemon parses it, notifies and renders it as it always has. Serializing
// keeps every chip a real mention: it adds a space where the text around a
// chip would otherwise extend the name or hide the `@` (`a@b`, `@bob.x`).
// Parsing follows the daemon's rules (`board-core` `mention.rs`): no
// mention inside code spans or fences, after a backslash (`\@name`), in a
// URL or an email address, or followed by `@` or `/`.
import type { Agent, AgentState, BoardRole, Presence } from "./api/types";
import { charBefore, isAgentName, NAME_CHAR, NOT_BEFORE } from "./mentions";
import { delegateText, presenceText } from "./presenceText";

/** The agent a chip names: its id and handle (immutable). */
export interface ChipAgent {
  id: string;
  name: string;
}

export type Segment = { t: "text"; text: string } | { t: "chip"; agent: ChipAgent };

/**
 * A caret position in the model: text counts a unit per UTF-16 code unit
 * (as the DOM's offsets do), a chip counts one.
 */
export type Pos = number;

const text = (value: string): Segment => ({ t: "text", text: value });

/** Adjacent texts merged, empty texts dropped. */
export function normalize(segments: readonly Segment[]): Segment[] {
  const out: Segment[] = [];
  for (const segment of segments) {
    if (segment.t === "text") {
      if (segment.text === "") continue;
      const last = out[out.length - 1];
      if (last?.t === "text") out[out.length - 1] = text(last.text + segment.text);
      else out.push(segment);
    } else out.push(segment);
  }
  return out;
}

const unitLength = (segment: Segment): number => (segment.t === "text" ? segment.text.length : 1);

/** The model's length in caret units. */
export function modelLength(segments: readonly Segment[]): number {
  return segments.reduce((sum, segment) => sum + unitLength(segment), 0);
}

/** An email local-part character (the daemon's `is_email_local`). */
const EMAIL_LOCAL = /[A-Za-z0-9.!#$%&'*+\-/=?^_`{|}~]/;

/** Whether `domain` (what follows an `@`) starts with an email domain: `host.tld`, the last label alphabetic. */
function emailDomain(domain: string): boolean {
  const run = /^[A-Za-z0-9.-]*/.exec(domain)?.[0] ?? "";
  const dot = run.lastIndexOf(".");
  return dot > 0 && dot < run.length - 1 && /^[A-Za-z]+$/.test(run.slice(dot + 1));
}

/** Whether the `@` at `i` is an email address's, as the daemon reads one (`is_email_address`). */
function isEmailAt(source: string, i: number): boolean {
  return i > 0 && EMAIL_LOCAL.test(source[i - 1] ?? "") && emailDomain(source.slice(i + 1));
}

/** Whether text right after a chip would read as more of its name (or as `@x@y`, `@x/y`). */
function extendsName(after: string): boolean {
  let k = 0;
  // The daemon trims trailing `.` and `-`, unless more of the name follows.
  while (after[k] === "." || after[k] === "-") k += 1;
  const c = after[k];
  if (c === undefined) return false;
  return /[A-Za-z0-9_]/.test(c) || c === "@" || c === "/";
}

/**
 * The stored text: each chip as `@handle`, with a space added where the
 * neighbouring text would stop it being a mention. Text is kept as typed.
 */
export function serialize(segments: readonly Segment[]): string {
  return serializeWithChips(segments).text;
}

/** The stored text and where each chip's `@` lands in it (in chip order). */
function serializeWithChips(segments: readonly Segment[]): { text: string; chips: number[] } {
  let out = "";
  const chips: number[] = [];
  segments.forEach((segment, i) => {
    if (segment.t === "text") {
      if (segments[i - 1]?.t === "chip" && extendsName(segment.text)) out += " ";
      out += segment.text;
      return;
    }
    // A space where the text before would hide the `@` (`a@b`) or make an email of a dotted handle (`**@bob.dev`).
    if (out !== "" && (NOT_BEFORE.test(charBefore(out, out.length)) || (EMAIL_LOCAL.test(out[out.length - 1] ?? "") && emailDomain(segment.agent.name)))) out += " ";
    chips.push(out.length);
    out += `@${segment.agent.name}`;
    if (segments[i + 1]?.t === "chip") out += " ";
  });
  return { text: out, chips };
}

// ---- Code, escapes and URLs: where `@name` is not a mention --------------------

/**
 * The daemon's block structure (`board-core` `mention/blocks.rs`, itself a port of the renderer's
 * `blocks`): the paragraphs and headings whose text it reads for mentions, line by line, with the
 * source index each line's kept text starts at. Fenced code is dropped; a fence ends with its
 * list item or quote. Linear in the input; nesting stops at `MAX_BLOCK_DEPTH`.
 */
interface Part {
  text: string;
  base: number;
}
interface Line {
  text: string;
  base: number;
}

/** Deepest block nesting (quotes and lists); deeper markers stay text. */
const MAX_BLOCK_DEPTH = 8;

/** The paragraphs and headings of `source` as the daemon reads them, in order. */
export function inlineRuns(source: string): Part[][] {
  const runs: Part[][] = [];
  blocks(splitLines(source), 0, runs);
  return runs;
}

/** Splits on `\n`, `\r\n` and `\r`, expanding leading tabs to four spaces each. */
function splitLines(source: string): Line[] {
  const lines: Line[] = [];
  let start = 0;
  for (let k = 0; k <= source.length; k += 1) {
    const c = source[k];
    if (k < source.length && c !== "\n" && c !== "\r") continue;
    const raw = source.slice(start, k);
    let tabs = 0;
    while (raw[tabs] === "\t") tabs += 1;
    lines.push({ text: tabs === 0 ? raw : "    ".repeat(tabs) + raw.slice(tabs), base: start - 3 * tabs });
    if (c === "\r" && source[k + 1] === "\n") k += 1;
    start = k + 1;
  }
  return lines;
}

const isBlank = (line: string): boolean => /^[ \t]*$/.test(line);
function leadingSpaces(line: string): number {
  let n = 0;
  while (line[n] === " ") n += 1;
  return n;
}
/** Up to three spaces of indentation, or null for four or more. */
function indentOf(line: string): number | null {
  const n = leadingSpaces(line);
  return n <= 3 ? n : null;
}
const LINE_SEPARATOR = /[\u2028\u2029]/;

function fenceOpen(line: string): { marker: string; len: number } | null {
  const indent = indentOf(line);
  if (indent === null) return null;
  const rest = line.slice(indent);
  const marker = rest[0];
  if (marker !== "`" && marker !== "~") return null;
  let len = 0;
  while (rest[len] === marker) len += 1;
  if (len < 3) return null;
  const info = rest.slice(len);
  if (LINE_SEPARATOR.test(info) || (marker === "`" && info.trim().includes("`"))) return null;
  return { marker, len };
}

function isFenceClose(line: string, marker: string, len: number): boolean {
  const trimmed = line.trim();
  if (leadingSpaces(line) > 3 || trimmed.length < len) return false;
  for (const c of trimmed) if (c !== marker) return false;
  return true;
}

function isThematicBreak(line: string): boolean {
  const indent = indentOf(line);
  if (indent === null) return false;
  const rest = line.slice(indent);
  const first = rest[0];
  if (first !== "-" && first !== "*" && first !== "_") return false;
  let count = 0;
  for (const c of rest) {
    if (c === first) count += 1;
    else if (c !== " " && c !== "\t") return false;
  }
  return count >= 3;
}

/** A quote line's content, after `>` and one optional space. */
function quoteContent(line: string): string | null {
  const indent = indentOf(line);
  if (indent === null || line[indent] !== ">") return null;
  const rest = line.slice(indent + 1);
  return rest.startsWith(" ") ? rest.slice(1) : rest;
}

/** An ATX heading's `#` count. */
function headingLevel(line: string): number | null {
  const indent = indentOf(line);
  if (indent === null) return null;
  let hashes = 0;
  while (line[indent + hashes] === "#") hashes += 1;
  if (hashes < 1 || hashes > 6) return null;
  const after = line[indent + hashes];
  return after === undefined || after === " " || after === "\t" ? hashes : null;
}

/** A heading's text, and where it starts in `line`. */
function headingText(line: string, hashes: number): { text: string; offset: number } {
  const trimmed = line.trimStart();
  const after = trimmed.slice(hashes);
  const content = after.trimStart();
  const offset = line.length - trimmed.length + hashes + (after.length - content.length);
  let rest = content.trimEnd();
  // A closing run of `#`, when separated by a space, is not content.
  let end = rest.length;
  while (end > 0 && rest[end - 1] === "#") end -= 1;
  if (end === 0) rest = "";
  else if (end < rest.length && (rest[end - 1] === " " || rest[end - 1] === "\t")) rest = rest.slice(0, end).trimEnd();
  return { text: rest, offset };
}

interface ListMarker {
  /** Where the item's content starts (marker plus its spacing). */
  offset: number;
  ordered: boolean;
  /** `-`, `*`, `+`, `.` or `)`: a different one starts a new list. */
  delimiter: string;
  start: number;
  rest: string;
}

function listMarker(line: string): ListMarker | null {
  const indent = indentOf(line);
  if (indent === null) return null;
  const rest = line.slice(indent);
  const first = rest[0];
  if (first === undefined) return null;
  let markerLen: number;
  let ordered = false;
  let delimiter = first;
  let start = 1;
  if (first === "-" || first === "*" || first === "+") markerLen = 1;
  else {
    let digits = 0;
    while (/[0-9]/.test(rest[digits] ?? "")) digits += 1;
    if (digits < 1 || digits > 9) return null;
    delimiter = rest[digits] ?? "";
    if (delimiter !== "." && delimiter !== ")") return null;
    markerLen = digits + 1;
    ordered = true;
    start = Number(rest.slice(0, digits));
  }
  const after = rest.slice(markerLen);
  let spacing = 0;
  while (after[spacing] === " " || after[spacing] === "\t") spacing += 1;
  if ((spacing === 0 && after !== "") || LINE_SEPARATOR.test(after)) return null;
  // Five or more spaces after the marker: content starts after one of them.
  const gap = spacing === 0 || spacing > 4 ? 1 : spacing;
  return { offset: indent + markerLen + gap, ordered, delimiter, start, rest: spacing > 4 ? after.slice(1) : after.slice(spacing) };
}

/** Whether `line` starts a block that interrupts a paragraph. */
function interrupts(line: string, depth: number): boolean {
  if (headingLevel(line) !== null || isThematicBreak(line) || fenceOpen(line) !== null) return true;
  if (depth >= MAX_BLOCK_DEPTH) return false;
  if (quoteContent(line) !== null) return true;
  // An empty item, or an ordered list not starting at 1, does not interrupt a paragraph.
  const marker = listMarker(line);
  return marker !== null && marker.rest.trim() !== "" && (!marker.ordered || marker.start === 1);
}

function keep(run: Part[], line: Line): void {
  const start = line.text.trimStart();
  run.push({ text: start.trimEnd(), base: line.base + line.text.length - start.length });
}

function blocks(lines: readonly Line[], depth: number, out: Part[][]): void {
  let i = 0;
  while (i < lines.length) {
    const line = (lines[i] as Line).text;
    if (isBlank(line)) {
      i += 1;
      continue;
    }
    const fence = fenceOpen(line);
    if (fence !== null) {
      i += 1;
      while (i < lines.length && !isFenceClose((lines[i] as Line).text, fence.marker, fence.len)) i += 1;
      i += 1; // The closing fence, or past the end.
      continue;
    }
    const level = headingLevel(line);
    if (level !== null) {
      const { text: heading, offset } = headingText(line, level);
      out.push([{ text: heading, base: (lines[i] as Line).base + offset }]);
      i += 1;
      continue;
    }
    if (isThematicBreak(line)) {
      i += 1;
      continue;
    }
    if (depth < MAX_BLOCK_DEPTH && quoteContent(line) !== null) {
      const inner: Line[] = [];
      let lazy = false;
      while (i < lines.length) {
        const next = lines[i] as Line;
        const content = quoteContent(next.text);
        if (content !== null) {
          inner.push({ text: content, base: next.base + next.text.length - content.length });
          lazy = !isBlank(content);
        } else if (lazy && !isBlank(next.text) && !interrupts(next.text, depth)) inner.push(next);
        else break;
        i += 1;
      }
      blocks(inner, depth + 1, out);
      continue;
    }
    const first = depth < MAX_BLOCK_DEPTH ? listMarker(line) : null;
    if (first !== null) {
      i = list(lines, i, first, depth, out);
      continue;
    }
    // A paragraph: lines up to a blank line or a block that interrupts it.
    const run: Part[] = [];
    keep(run, lines[i] as Line);
    i += 1;
    while (i < lines.length && !isBlank((lines[i] as Line).text) && !interrupts((lines[i] as Line).text, depth)) {
      keep(run, lines[i] as Line);
      i += 1;
    }
    out.push(run);
  }
}

/** A list starting at `lines[i]`; returns the index after it. */
function list(lines: readonly Line[], i: number, first: ListMarker, depth: number, out: Part[][]): number {
  let current: ListMarker | null = first;
  while (current !== null) {
    const marker: ListMarker = current;
    current = null;
    const item: Line[] = [{ text: marker.rest, base: (lines[i] as Line).base + marker.offset }];
    let blankRun = false;
    let lazy = marker.rest.trim() !== "";
    i += 1;
    while (i < lines.length) {
      const line = lines[i] as Line;
      if (isBlank(line.text)) {
        item.push({ text: "", base: 0 });
        blankRun = true;
        lazy = false;
        i += 1;
        continue;
      }
      if (leadingSpaces(line.text) >= marker.offset) {
        item.push({ text: line.text.slice(marker.offset), base: line.base + marker.offset });
        blankRun = false;
        lazy = true;
        i += 1;
        continue;
      }
      const sibling = listMarker(line.text);
      if (sibling !== null && sibling.ordered === marker.ordered && sibling.delimiter === marker.delimiter && !isThematicBreak(line.text)) {
        current = sibling;
        break;
      }
      if (!blankRun && lazy && !interrupts(line.text, depth)) {
        item.push(line);
        i += 1;
        continue;
      }
      break;
    }
    while (item.length > 0 && isBlank((item[item.length - 1] as Line).text)) item.pop();
    blocks(item, depth + 1, out);
  }
  return i;
}

/** A run's text as the daemon's inline scan reads it: its parts joined by `\n`. */
const runText = (run: readonly Part[]): string => run.map((part) => part.text).join("\n");

/** Maps indexes in a run's text back to the source: `at(k)` for each `k` in increasing order. */
function sourceIndex(run: readonly Part[]): (k: number) => number {
  let part = 0;
  let start = 0;
  return (k) => {
    while (part < run.length - 1 && k > start + (run[part] as Part).text.length) {
      start += (run[part] as Part).text.length + 1;
      part += 1;
    }
    return (run[part] as Part).base + (k - start);
  };
}

/**
 * Where the daemon reads no mention as `[start, end)` source ranges, ascending: everything outside
 * its paragraphs and headings (fenced code, block markers), and code spans inside them (a backtick
 * run closed by the next run of the same length in the same paragraph; an escaped backtick opens
 * nothing). Ranges are trimmed of whitespace at both ends.
 */
export function codeRanges(source: string): Array<[number, number]> {
  return codeAndRuns(source).code;
}

/** The code ranges, and each run with its code spans in run-text indexes (for `deadParagraphs`). */
function codeAndRuns(source: string): { code: Array<[number, number]>; runs: Array<{ run: Part[]; text: string; spans: Array<[number, number]> }> } {
  const code: Array<[number, number]> = [];
  const gap = (from: number, to: number): void => {
    while (from < to && /\s/.test(source[from] ?? "")) from += 1;
    while (to > from && /\s/.test(source[to - 1] ?? "")) to -= 1;
    if (from < to) code.push([from, to]);
  };
  const runs: Array<{ run: Part[]; text: string; spans: Array<[number, number]> }> = [];
  let read = 0;
  for (const run of inlineRuns(source)) {
    for (const part of run) {
      gap(read, part.base);
      read = Math.max(read, part.base + part.text.length);
    }
    const text = runText(run);
    const spans = codeSpans(text);
    const at = sourceIndex(run);
    for (const [from, to] of spans) code.push([at(from), at(to - 1) + 1]);
    runs.push({ run, text, spans });
  }
  gap(read, source.length);
  code.sort((a, b) => a[0] - b[0]);
  return { code, runs };
}

/** The code spans of one run's text, as the daemon finds them: each closer is the next run of the same length (one cursor per length, so linear). */
function codeSpans(text: string): Array<[number, number]> {
  const byLen = new Map<number, { starts: number[]; at: number }>();
  for (let k = 0; k < text.length; ) {
    if (text[k] !== "`") {
      k += 1;
      continue;
    }
    const start = k;
    while (text[k] === "`") k += 1;
    const entry = byLen.get(k - start) ?? { starts: [], at: 0 };
    entry.starts.push(start);
    byLen.set(k - start, entry);
  }
  const spans: Array<[number, number]> = [];
  for (let k = 0; k < text.length; ) {
    const c = text[k];
    if (c === "\\" && ESCAPABLE.test(text[k + 1] ?? "")) {
      k += 2;
      continue;
    }
    if (c !== "`") {
      k += 1;
      continue;
    }
    let n = 0;
    while (text[k + n] === "`") n += 1;
    const entry = byLen.get(n);
    let close: number | undefined;
    if (entry !== undefined) {
      while (entry.at < entry.starts.length && (entry.starts[entry.at] as number) < k + n) entry.at += 1;
      close = entry.starts[entry.at];
    }
    if (close === undefined) {
      k += n;
      continue;
    }
    spans.push([k, close + n]);
    k = close + n;
  }
  return spans;
}

/**
 * Link destinations and autolinks as `[start, end)` ranges, as the daemon
 * skips them: the parenthesised part after an unescaped `](` (balanced
 * parentheses, a quoted title included, within one paragraph) and
 * `<scheme:...>` autolinks. Mentions there are not read.
 */
export function linkRanges(source: string): Array<[number, number]> {
  const ranges: Array<[number, number]> = [];
  for (let i = source.indexOf("]("); i >= 0; i = source.indexOf("](", i + 1)) {
    if (escaped(source, i)) continue;
    const open = i + 1;
    let depth = 0;
    let from = open;
    // A `<…>` destination runs to its `>` (the daemon's `link_target`): its parentheses are text.
    let angle = open + 1;
    while (angle < source.length && angle - open < 2048 && /[ \t\n]/.test(source[angle] ?? "")) angle += 1;
    if (source[angle] === "<") {
      let close = angle + 1;
      while (close < source.length && close - open < 2048 && !/[><\n[\]]/.test(source[close] ?? "")) close += 1;
      if (source[close] === ">") {
        depth = 1;
        from = close + 1;
      }
    }
    /** The quote of a link title being read (`"` or `'`): its parentheses are text. */
    let quote: string | null = null;
    // Bounded, so many unclosed `](` stay linear per keystroke.
    for (let k = from; k < source.length && k - open < 2048; k += 1) {
      const c = source[k];
      if (c === "\\") {
        k += 1;
        continue;
      }
      if (c === "\n" && source[k + 1] === "\n") break;
      if (quote !== null) {
        if (c === quote) quote = null;
        continue;
      }
      if ((c === '"' || c === "'") && /\s/.test(source[k - 1] ?? "")) {
        quote = c;
        continue;
      }
      if (c === "(") depth += 1;
      else if (c === ")") {
        depth -= 1;
        if (depth === 0) {
          ranges.push([open, k + 1]);
          break;
        }
      }
    }
  }
  // The body takes any character above a space but `<` and `>` (the daemon's `autolink_len`; U+00A0 too).
  const autolink = /<[A-Za-z][A-Za-z0-9+.-]{1,31}:[^<>\u0000- ]*>/g;
  for (let m = autolink.exec(source); m !== null; m = autolink.exec(source)) ranges.push([m.index, m.index + m[0].length]);
  // `<local@domain>` email autolinks (the renderer's `EMAIL`), which the daemon skips whole too.
  const email = /<[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*>/g;
  for (let m = email.exec(source); m !== null; m = email.exec(source)) ranges.push([m.index, m.index + m[0].length]);
  return ranges;
}

/** The last text's skip ranges: the editor asks again for the same text on every check of one edit. */
let skipCache: { source: string; ranges: Array<[number, number]> } | null = null;

/**
 * The paragraphs and headings the daemon gives up on and reads no mention in at all
 * (`inline_unreached` returns `None`), as source ranges: one holding a URL whose host is not plain
 * ASCII (non-ASCII letters, an `xn--` label, or percent-encoding: the daemon can't decide its
 * end), or a link whose text could nest 16 or more levels. Where the editor's scans and the
 * daemon's single pass could part ways (a backtick inside a URL; a backtick or bracket inside a
 * link destination or autolink, which the daemon skips whole) the paragraph counts as given up on
 * too. Erring towards dropping a chip is safe (the text still says `@name`); keeping one the
 * daemon drops would show a mention nobody receives.
 */
export function deadParagraphs(source: string): Array<[number, number]> {
  return deadRuns(source, codeAndRuns(source).runs, linkRanges(source), [...urlRanges(source), ...renderedUrlRanges(source)]);
}

const RENDERED_URL = /https?:\/\//giu;

/**
 * The bare URLs the renderer links (the daemon's `bare_url`): `http://` or `https://` after
 * anything but a letter or digit (the renderer allows the start, a space, `(`, `*`, `_` or `~`;
 * erring wider only skips more), running to a space, `<`, `>`, `[` or `]`. One forward pass.
 */
function renderedUrlRanges(source: string): Array<[number, number]> {
  const ranges: Array<[number, number]> = [];
  RENDERED_URL.lastIndex = 0;
  for (let match = RENDERED_URL.exec(source); match !== null; match = RENDERED_URL.exec(source)) {
    const start = match.index;
    if (start > 0 && /[A-Za-z0-9]/.test(source[start - 1] ?? "")) continue;
    let end = RENDERED_URL.lastIndex;
    while (end < source.length && !/[\s<>[\]]/.test(source[end] ?? "")) end += 1;
    ranges.push([start, end]);
    RENDERED_URL.lastIndex = end;
  }
  return ranges;
}

function deadRuns(
  source: string,
  runs: ReadonlyArray<{ run: Part[]; text: string; spans: Array<[number, number]> }>,
  links: ReadonlyArray<[number, number]>,
  urls: ReadonlyArray<[number, number]>,
): Array<[number, number]> {
  // Skipped spans the two scans could read differently, ascending by start.
  const unsure = [
    // A backslash escape: the daemon judges the destination's host after removing it (`\-\-`).
    ...links.filter(([from, to]) => /[`[\]]|\\[!-/:-@[-`{-~]/.test(source.slice(from, to))),
    ...urls.filter(([from, to]) => source.slice(from, to).includes("`")),
  ].sort((a, b) => a[0] - b[0]);
  const out: Array<[number, number]> = [];
  let u = 0;
  for (const { run, text, spans } of runs) {
    const first = run[0];
    const last = run[run.length - 1];
    if (first === undefined || last === undefined) continue;
    const from = first.base;
    const to = last.base + last.text.length;
    while (u < unsure.length && (unsure[u] as [number, number])[1] <= from) u += 1;
    const overlaps = u < unsure.length && (unsure[u] as [number, number])[0] < to;
    if (overlaps || oddHost(text) || deepLinkText(text, spans)) out.push([from, to]);
  }
  return out;
}

/** `http://` or `https://`: the only URLs whose host the daemon may be unable to judge (`is_safe_href`, `bare_url`). */
const SCHEME = /https?:\/\//giu;

/**
 * Whether a run holds an `http(s)://` URL whose host isn't plain ASCII (non-ASCII letters, an
 * `xn--` label, or a `%`: the daemon decodes it first), read as the daemon's
 * `special_url_parses` reads it: leading `/` and `\` skipped, the authority up to `/`, `\`, `?`,
 * `#` or what ends a bare URL (a space, `<`, `>`, `[`, `]`), the host after its last `@` and
 * before its port. Other text (`résumé.pdf`) is never a host to the daemon. Every scheme is
 * checked, one inside another URL's authority too; the authority's end, its last `@` and the
 * next `:` are precomputed, so the pass stays linear.
 */
function oddHost(text: string): boolean {
  if (!/https?:\/\//i.test(text)) return false;
  const n = text.length;
  const stop = new Int32Array(n + 1);
  const lastAt = new Int32Array(n + 1);
  const colon = new Int32Array(n + 1);
  stop[n] = n;
  lastAt[n] = -1;
  colon[n] = n;
  for (let i = n - 1; i >= 0; i -= 1) {
    const c = text[i] ?? "";
    const ends = /[\s/\\?#<>[\]]/.test(c);
    stop[i] = ends ? i : (stop[i + 1] as number);
    lastAt[i] = ends ? -1 : (lastAt[i + 1] as number) >= 0 ? (lastAt[i + 1] as number) : c === "@" ? i : -1;
    colon[i] = c === ":" ? i : (colon[i + 1] as number);
  }
  let checked = -1;
  SCHEME.lastIndex = 0;
  for (let match = SCHEME.exec(text); match !== null; match = SCHEME.exec(text)) {
    let from = SCHEME.lastIndex;
    while (text[from] === "/" || text[from] === "\\") from += 1;
    const at = lastAt[from] as number;
    const start = at >= 0 ? at + 1 : from;
    // Schemes in one authority share its host after an `@`: judge it once.
    if (start === checked) continue;
    checked = start;
    const name = trimEnd(text.slice(start, Math.min(colon[start] as number, stop[from] as number)));
    if (name.includes("%") || [...name].some((c) => c.charCodeAt(0) > 0x7f) || name.toLowerCase().split(".").some((label) => label.startsWith("xn--"))) return true;
  }
  return false;
}

/** `host` without trailing sentence punctuation, by a loop (`/[.,]+$/` backtracks on a long run of dots). */
function trimEnd(host: string): string {
  let end = host.length;
  while (end > 0 && ".,;!?)]}".includes(host.charAt(end - 1))) end -= 1;
  return host.slice(0, end);
}

/** The daemon's escapable characters after `\` (ASCII punctuation). */
const ESCAPABLE = /[!-/:-@[-`{-~]/;
/** A `<scheme:…>` autolink at `lastIndex` (the daemon's `autolink_len`). */
const AUTOLINK_AT = /<[a-zA-Z][a-zA-Z0-9+.-]{1,31}:[^<>\u0000- ]*>/y;

/**
 * Whether a link's text (`[text](`) could nest 16 or more levels, as the daemon counts them
 * (`inline_unreached`), in one linear pass over a run's text. A running count of nesting units
 * (each emphasis delimiter `*`, `_`, `~`, each link, autolink `<` and bare URL) is pushed at each
 * `[` and compared at the `]` that opens a link with `(`. The run's code spans and escaped
 * characters are skipped, and an autolink is skipped whole, as the daemon skips them. Every `<`
 * and every `http`/`www.` counts, and every `](` closes a link: overcounting only drops chips,
 * the safe direction.
 */
function deepLinkText(text: string, spans: ReadonlyArray<[number, number]>): boolean {
  const brackets: number[] = [];
  let units = 0;
  let span = 0;
  for (let i = 0; i < text.length; i += 1) {
    let skip = spans[span];
    while (skip !== undefined && skip[1] <= i) skip = spans[(span += 1)];
    if (skip !== undefined && skip[0] <= i) {
      i = skip[1] - 1;
      continue;
    }
    const c = text[i];
    if (c === "\\" && ESCAPABLE.test(text[i + 1] ?? "")) i += 1;
    else if (c === "<") {
      units += 1;
      AUTOLINK_AT.lastIndex = i;
      if (AUTOLINK_AT.test(text)) i = AUTOLINK_AT.lastIndex - 1;
    } else if (c === "*" || c === "_" || c === "~") units += 1;
    else if (c === "[") brackets.push(units);
    else if (c === "]") {
      const opened = brackets.pop();
      if (text[i + 1] === "(") {
        if (units - (opened ?? units) >= 16) return true;
        units += 1;
      }
    } else if ((c === "h" || c === "H") && /^https?:\/\//i.test(text.slice(i, i + 8))) units += 1;
    else if ((c === "w" || c === "W") && /^www\./i.test(text.slice(i, i + 4))) units += 1;
  }
  return false;
}

/** Where the daemon reads no mention: code, link destinations, autolinks, URLs and paragraphs it gives up on. Cached for the last text. */
function skipRanges(source: string): Array<[number, number]> {
  if (skipCache?.source === source) return skipCache.ranges;
  const { code, runs } = codeAndRuns(source);
  const links = linkRanges(source);
  const urls = [...urlRanges(source), ...renderedUrlRanges(source)];
  const ranges = merge([...code, ...links, ...urls, ...deadRuns(source, runs, links, urls)]);
  skipCache = { source, ranges };
  return ranges;
}

/** `ranges` sorted and merged, so `inRanges` can search them. */
function merge(ranges: Array<[number, number]>): Array<[number, number]> {
  ranges.sort((a, b) => a[0] - b[0]);
  const out: Array<[number, number]> = [];
  for (const [from, to] of ranges) {
    const last = out[out.length - 1];
    if (last !== undefined && from <= last[1]) last[1] = Math.max(last[1], to);
    else out.push([from, to]);
  }
  return out;
}

/** Whether `i` lies in one of `ranges` (sorted and merged), by binary search. */
function inRanges(ranges: ReadonlyArray<[number, number]>, i: number): boolean {
  let low = 0;
  let high = ranges.length;
  while (low < high) {
    const mid = (low + high) >> 1;
    if ((ranges[mid] as [number, number])[1] <= i) low = mid + 1;
    else high = mid;
  }
  const range = ranges[low];
  return range !== undefined && range[0] <= i;
}

/** Whether a URL may start at `at` (the daemon's left boundary): nothing before, or not a letter, digit, `_`, `.`, `-` or `@`. */
const urlBoundary = (source: string, at: number): boolean => at === 0 || !NOT_BEFORE.test(charBefore(source, at));

/** The daemon's host check: a dotted name with an alphabetic last label, a dotted IPv4, or `localhost`. */
function validUrlHost(host: string): boolean {
  const dot = host.lastIndexOf(".");
  if (dot < 0) return host.toLowerCase() === "localhost";
  const name = host.slice(0, dot);
  const suffix = host.slice(dot + 1);
  if (name === "" || suffix === "") return false;
  return /^[A-Za-z]+$/.test(suffix) || host.split(".").every((part) => /^[0-9]+$/.test(part));
}

/**
 * The URLs in `source` as `[start, end)` ranges, as the daemon finds them
 * (`url_end`, `bare_url_end`): from a left boundary, `http://`, `https://`
 * or `www.`, or a bare `host.tld` authority (also `user@host`), running to
 * the next space; a scan resumes after a URL's end. One forward pass: the
 * authority's end is precomputed per position, so a long text without
 * spaces (minified JSON with many `@`) stays fast.
 */
export function urlRanges(source: string): Array<[number, number]> {
  const n = source.length;
  // stop[i]: the first index at or after i holding a space, `/`, `?` or `#` (the authority's end).
  const stop = new Int32Array(n + 1);
  stop[n] = n;
  for (let i = n - 1; i >= 0; i -= 1) stop[i] = /[\s/?#]/.test(source[i] ?? "") ? i : (stop[i + 1] as number);
  const ranges: Array<[number, number]> = [];
  let k = 0;
  while (k < n) {
    const c = source[k] ?? "";
    if (/\s/.test(c) || !urlBoundary(source, k)) {
      k += 1;
      continue;
    }
    const scheme = (c === "h" || c === "H" || c === "w" || c === "W") && /^(?:https?:\/\/|www\.)/i.test(source.slice(k, k + 8));
    if (scheme || bareUrlAt(source, k, stop[k] as number)) {
      let end = k;
      while (end < n && !/\s/.test(source[end] ?? "")) end += 1;
      ranges.push([k, end]);
      k = end;
      continue;
    }
    k += 1;
  }
  return ranges;
}

/** Whether a bare URL (`host.tld/...`, the daemon's `bare_url_end`) starts at `at`, its authority ending at `stop`. */
function bareUrlAt(source: string, at: number, stop: number): boolean {
  if (!/[A-Za-z0-9]/.test(source[at] ?? "") || stop - at > 512) return false;
  const authority = source.slice(at, stop);
  const hostPort = authority.slice(authority.lastIndexOf("@") + 1);
  const host = (hostPort.split(":")[0] ?? "").replace(/[.,;!?)\]}]+$/, "");
  return validUrlHost(host);
}

/** Whether `@` at `i` is escaped by an odd run of backslashes. */
function escaped(source: string, i: number): boolean {
  let n = 0;
  while (source[i - 1 - n] === "\\") n += 1;
  return n % 2 === 1;
}

/** A mention's name at `i` (the `@`) by the daemon's rules, or null: `{ name, end }` with `end` after the name. */
function mentionAt(source: string, i: number, code: ReadonlyArray<[number, number]>): { name: string; end: number } | null {
  if (source[i] !== "@") return null;
  if (i > 0 && NOT_BEFORE.test(charBefore(source, i))) return null;
  if (escaped(source, i) || inRanges(code, i) || isEmailAt(source, i)) return null;
  let k = i + 1;
  while (k < source.length && NAME_CHAR.test(source[k] ?? "")) k += 1;
  const after = source[k];
  if (after === "@" || after === "/") return null;
  // A bare URL starting inside the handle (`@x_https://…`): the renderer starts one after `_`, so
  // the daemon doesn't read it as a mention (`starts_bare_url_inside`).
  if (source.startsWith("://", k) && /_https?$/i.test(source.slice(i + 1, k))) return null;
  let end = k;
  while (end > i + 1 && (source[end - 1] === "." || source[end - 1] === "-")) end -= 1;
  const name = source.slice(i + 1, end).toLowerCase();
  return isAgentName(name) ? { name, end } : null;
}

/**
 * Stored or pasted text as segments: each `@name` the daemon would read as
 * a mention and `resolve` knows becomes a chip; everything else, unknown
 * names included, stays text.
 */
export function parseText(source: string, resolve: (name: string) => ChipAgent | undefined): Segment[] {
  const code = skipRanges(source);
  const out: Segment[] = [];
  let from = 0;
  for (let i = source.indexOf("@"); i >= 0; i = source.indexOf("@", i + 1)) {
    const found = mentionAt(source, i, code);
    if (found === null) continue;
    const agent = resolve(found.name);
    if (agent === undefined) continue;
    out.push(text(source.slice(from, i)), { t: "chip", agent: { id: agent.id, name: agent.name } });
    from = found.end;
    i = found.end - 1;
  }
  out.push(text(source.slice(from)));
  return normalize(out);
}

/**
 * The chips the daemon would not read as mentions where they now stand
 * (after a backslash, in code, in a URL: a paste or an edit put them
 * there) turned back into their `@handle` text, so the editor never shows
 * a mention that notifies no one. Unchanged segments are returned as is.
 */
/** At most this many distinct names per text are mentions (`board-core` `MAX_DISTINCT_MENTIONS`). */
export const MAX_DISTINCT_MENTIONS = 20;
/** At most this many mention occurrences per text (`MAX_MENTION_OCCURRENCES`). */
export const MAX_MENTION_OCCURRENCES = 64;

/**
 * The mentions the daemon would store for `source`, by the `@`'s index:
 * every `@name` its rules read as a mention (known or not), in order, up to
 * 64 occurrences and 20 distinct names; a name first seen past either limit
 * never counts, and repeats of an allowed name count while there is room.
 */
export function recognizedMentions(source: string): Map<number, string> {
  const skip = skipRanges(source);
  const names = new Set<string>();
  const allowed = new Set<string>();
  const out = new Map<number, string>();
  for (let i = source.indexOf("@"); i >= 0; i = source.indexOf("@", i + 1)) {
    const found = mentionAt(source, i, skip);
    if (found === null) continue;
    const room = out.size < MAX_MENTION_OCCURRENCES;
    if (!names.has(found.name)) {
      names.add(found.name);
      if (room && names.size <= MAX_DISTINCT_MENTIONS) {
        allowed.add(found.name);
        out.set(i, found.name);
      }
    } else if (room && allowed.has(found.name)) out.set(i, found.name);
    i = found.end - 1;
  }
  return out;
}

export function demoteChips(segments: readonly Segment[], pos: Pos = 0): { segments: Segment[]; pos: Pos; changed: boolean } {
  const { text: stored, chips } = serializeWithChips(segments);
  if (chips.length === 0) return { segments: [...segments], pos, changed: false };
  const recognized = recognizedMentions(stored);
  let index = 0;
  let at = 0;
  let caret = pos;
  let changed = false;
  const out = segments.map((segment): Segment => {
    const start = at;
    at += unitLength(segment);
    if (segment.t !== "chip") return segment;
    const where = chips[index] as number;
    index += 1;
    // A chip stays one only where the daemon stores this very mention (its rules and its per-text limits).
    if (recognized.get(where) === segment.agent.name.toLowerCase()) return segment;
    changed = true;
    // The chip (one unit) becomes `@name` text: a caret after it moves on by the name's length.
    if (pos > start) caret += segment.agent.name.length;
    return text(`@${segment.agent.name}`);
  });
  return changed ? { segments: normalize(out), pos: caret, changed } : { segments: [...segments], pos, changed };
}

// ---- Editing --------------------------------------------------------------------

/** The segments before and after `pos`, splitting a text at it. */
function splitAt(segments: readonly Segment[], pos: Pos): [Segment[], Segment[]] {
  const before: Segment[] = [];
  const after: Segment[] = [];
  let at = 0;
  for (const segment of segments) {
    const size = unitLength(segment);
    if (at + size <= pos) before.push(segment);
    else if (at >= pos) after.push(segment);
    else if (segment.t === "text") {
      before.push(text(segment.text.slice(0, pos - at)));
      after.push(text(segment.text.slice(pos - at)));
    }
    at += size;
  }
  return [before, after];
}

/** The segments of `[from, to)`: a copy's content, serialized for the clipboard. */
export function sliceSegments(segments: readonly Segment[], from: Pos, to: Pos): Segment[] {
  const [, after] = splitAt(segments, Math.min(from, to));
  const [inside] = splitAt(after, Math.abs(to - from));
  return normalize(inside);
}

/** `[from, to)` replaced by `inserted`; the caret goes after the insertion. */
export function replaceRange(segments: readonly Segment[], from: Pos, to: Pos, inserted: readonly Segment[]): { segments: Segment[]; pos: Pos } {
  const [before] = splitAt(segments, Math.min(from, to));
  const [, after] = splitAt(segments, Math.max(from, to));
  return { segments: normalize([...before, ...inserted, ...after]), pos: Math.min(from, to) + modelLength(inserted) };
}

/** The unit just before `pos`: a chip, a character, or nothing. */
function unitBefore(segments: readonly Segment[], pos: Pos): Segment | undefined {
  let at = 0;
  for (const segment of segments) {
    const size = unitLength(segment);
    if (pos > at && pos <= at + size) return segment.t === "chip" ? segment : text(segment.text[pos - at - 1] ?? "");
    at += size;
  }
  return undefined;
}

/** Backspace right after a chip removes the chip whole; null when the unit before is text (the browser deletes it). */
export function deleteBackward(segments: readonly Segment[], pos: Pos): { segments: Segment[]; pos: Pos } | null {
  if (pos < 1 || unitBefore(segments, pos)?.t !== "chip") return null;
  return replaceRange(segments, pos - 1, pos, []);
}

/** Delete right before a chip removes it whole; null otherwise. */
export function deleteForward(segments: readonly Segment[], pos: Pos): { segments: Segment[]; pos: Pos } | null {
  if (unitBefore(segments, pos + 1)?.t !== "chip") return null;
  return replaceRange(segments, pos, pos + 1, []);
}

/**
 * Whether the paragraph ending `before` has a backtick run no later run
 * closes: an `@` after it is being typed inside a code span whose closing
 * backtick is still to come (`` `@na``), so no typeahead there.
 */
function openBacktick(before: string): boolean {
  const paragraph = before.slice(before.lastIndexOf("\n\n") + 1);
  let k = 0;
  while (k < paragraph.length) {
    if (paragraph[k] === "\\") {
      k += 2;
      continue;
    }
    if (paragraph[k] !== "`") {
      k += 1;
      continue;
    }
    let n = 0;
    while (paragraph[k + n] === "`") n += 1;
    const close = paragraph.indexOf("`".repeat(n), k + n);
    // A longer run does not close a shorter one; good enough for a hint while typing.
    if (close < 0) return true;
    let m = 0;
    while (paragraph[close + m] === "`") m += 1;
    k = close + m;
  }
  return false;
}

/** The `@prefix` being typed at the caret: its model range and the prefix (lowercase). */
export interface RichQuery {
  start: Pos;
  end: Pos;
  prefix: string;
}

/**
 * The mention being typed just before `pos`, or null. It lies in one text
 * segment (a chip ends it), starts at an `@` that could start a mention
 * there, and is not escaped (`\@`), in code or in a URL, so the typeahead
 * never opens where the daemon would not read a mention.
 */
export function queryAt(segments: readonly Segment[], pos: Pos): RichQuery | null {
  let at = 0;
  let serialPrefix: Segment[] = [];
  for (const [index, segment] of segments.entries()) {
    const size = unitLength(segment);
    if (segment.t === "text" && pos > at && pos <= at + size) {
      const local = segment.text.slice(0, pos - at);
      let k = local.length;
      while (k > 0 && local.length - k < 64 && NAME_CHAR.test(local[k - 1] ?? "")) k -= 1;
      if (k === 0 || local[k - 1] !== "@") return null;
      const atSign = k - 1;
      // The `@` as it will be stored: the serialized text before it, then this text up to the `@`.
      const stored = serialize([...serialPrefix, text(local.slice(0, atSign + 1))]);
      const i = stored.length - 1;
      // The whole text: a span or link closing after the caret still covers the `@` (positions before it are the same).
      const code = skipRanges(serialize(segments));
      if (i > 0 && NOT_BEFORE.test(charBefore(stored, i))) return null;
      if (escaped(stored, i) || inRanges(code, i) || openBacktick(stored.slice(0, i))) return null;
      // An email address as the daemon reads one, judged on the whole text (the domain may run past the caret).
      if (isEmailAt(serialize(segments), i)) return null;
      const prefix = local.slice(k).toLowerCase();
      if (prefix !== "" && !/^[a-z0-9]/.test(prefix)) return null;
      return { start: at + atSign, end: pos, prefix };
    }
    serialPrefix = [...serialPrefix, segment];
    at += size;
  }
  return null;
}

/** The query replaced by a chip for `agent` and a space (not doubled when one follows). */
export function pick(segments: readonly Segment[], query: RichQuery, agent: ChipAgent): { segments: Segment[]; pos: Pos } {
  const [, after] = splitAt(segments, query.end);
  const next = after[0];
  const spaced = next?.t === "text" && /^\s/.test(next.text);
  const inserted: Segment[] = spaced ? [{ t: "chip", agent }] : [{ t: "chip", agent }, text(" ")];
  const result = replaceRange(segments, query.start, query.end, inserted);
  // After an existing space, the caret skips it too.
  return spaced ? { segments: result.segments, pos: result.pos + 1 } : result;
}

// ---- A chip's status ------------------------------------------------------------

/** What a chip shows about its member, as text: the title, the accessible description. */
export interface ChipStatus {
  /** The presence dot's state class (`active`, `inactive`, `disabled`, `expired`), or null without presence. */
  dot: string | null;
  /** "agent · active · via claude · delegate of @x" and the like. */
  text: string;
  /** Whether the item at hand waits on this member. */
  waitedOn: boolean;
}

/**
 * A chip's status: for an agent its presence, harness and delegation; for a
 * person their presence and board role; for either, whether the item waits
 * on them. A member unknown to the directory reads "unknown agent".
 */
export function chipStatus(
  agent: Pick<Agent, "kind" | "harness" | "parent" | "state"> | undefined,
  presence: Presence | undefined,
  role: BoardRole | undefined,
  waitedOn: boolean,
  now: number,
): ChipStatus {
  if (agent === undefined) return { dot: null, text: waitedOn ? "unknown agent · this item waits on them" : "unknown agent", waitedOn };
  const human = agent.kind === "human";
  const parts: Array<string | null> = [human ? "person" : "agent"];
  const state: AgentState = agent.state;
  if (presence) parts.push(presenceText(presence, now));
  else if (state !== "active") parts.push(state);
  if (human) parts.push(role === "admin" || role === "member" ? role : null);
  else {
    parts.push(agent.harness ? `on ${agent.harness}` : null);
    parts.push(delegateText(agent.parent));
  }
  if (waitedOn) parts.push("this item waits on them");
  const dot = presence ? (presence.state === "active" || presence.state === "disabled" || presence.state === "expired" ? presence.state : "inactive") : null;
  return { dot, text: parts.filter((p): p is string => p !== null && p !== "").join(" · "), waitedOn };
}
