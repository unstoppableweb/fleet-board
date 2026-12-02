// A small markdown parser for agent-written text (descriptions, comments,
// instructions; ARCHITECTURE §9). It builds a plain tree that the view turns
// into DOM nodes (`views/Markdown.tsx`), never an HTML string:
//
// - raw HTML is not a construct here: `<script>` is text like any other;
// - a link is produced only for `http:`, `https:` and `mailto:` targets
//   (`safeHref`); any other link (`javascript:`, `data:`, relative) is shown
//   as its source text. A link that would hand an access token to this
//   page's daemon (`accessLink`) is not a link either, and shows no token:
//   its label, or its destination with the token values redacted, in a
//   marked `unlinked` inline;
// - every pass is linear in the input (no backtracking regex, bracket and
//   delimiter stacks whose look-back is bounded by "openers bottom" marks,
//   backtick runs indexed once, text kept as chunks), and nesting is capped
//   so neither parsing nor rendering recurses deeply.
//
// Supported: ATX headings, paragraphs (a single newline is kept as a line
// break), bullet and ordered lists (nested by indentation), block quotes,
// fenced code (``` or ~~~, an unclosed fence runs to the end), thematic
// breaks, `*em*`/`_em_`, `**strong**`/`__strong__`, `~~strike~~`, `code`
// spans, `[text](url)` links, `![alt](url)` (shown as a link), `<url>`
// autolinks, bare http(s) URLs and backslash escapes.
//
// Mentions (phase 15): given the daemon's mention spans (string indexes into
// the source, checked by `mentions.ts`), the parser tracks where each line's
// text came from and emits a typed `mention` inline for a text run that is
// exactly such a span: never generated markup. A span that does not map onto
// one run of the same text (inside code, a link destination, an escape, an
// autolink, split by markup), or one inside link text, stays plain text.
import type { AgentRef } from "./api/types";
import type { MentionSpan } from "./mentions";
import { accessLink, mayRedact, redactEdits, redactText, redactTracked, safeHref, shownTarget, type Edit } from "./safeLinks";
import { work } from "./workMeter";

export { accessLink, redactText, safeHref, shownTarget, UNLINKED_TITLE } from "./safeLinks";

export type Inline =
  | { t: "text"; v: string }
  | { t: "code"; v: string }
  /**
   * `v` is the source text (`@name`); the renderer shows the agent's current
   * name. `label` is that name as the post-parse pass redacted it, when the
   * parse was given a namer.
   */
  | { t: "mention"; v: string; agent: AgentRef; label?: string }
  | { t: "em" | "strong" | "del"; c: Inline[] }
  | { t: "link"; href: string; c: Inline[] }
  /** An access link to this daemon (`accessLink`), shown unlinked: its label, or its redacted destination. */
  | { t: "unlinked"; c: Inline[] };

export type Block =
  | { t: "p"; c: Inline[] }
  | { t: "h"; level: number; c: Inline[] }
  | { t: "pre"; lang?: string; v: string }
  | { t: "quote"; c: Block[] }
  | { t: "list"; ordered: boolean; start: number; items: Block[][] }
  /** A GitHub-style table: header cells, a column alignment each, body rows (as many cells as the header). */
  | { t: "table"; align: TableAlign[]; head: Inline[][]; rows: Inline[][][] }
  | { t: "hr" };

export type TableAlign = "left" | "center" | "right" | null;

/** Widest table the parser builds; a wider one stays a paragraph. */
export const MAX_TABLE_COLUMNS = 64;
/**
 * Most table cells one document holds (headers and rows, across every
 * table): rows past it end their table, and later tables stay paragraphs.
 */
export const MAX_TABLE_CELLS = 10_000;

/** Table cells still allowed in the document being parsed (`parseMarkdown` resets it). */
let tableCellBudget = MAX_TABLE_CELLS;

/** Deepest block nesting (quotes and lists); deeper markers stay text. */
export const MAX_BLOCK_DEPTH = 8;
/** Deepest inline nesting (emphasis and links); deeper delimiters stay text. */
export const MAX_INLINE_DEPTH = 16;

/** A character before which a bare link may start (`/`, `#` or `http`): space, an opening mark or a quote. */
const LINK_BOUNDARY = /[\s(*_~"']/;


// ---- Blocks -------------------------------------------------------------------

// A line is split on \n and \r only, so it may hold U+2028 or U+2029, which
// `.` does not match: a `(.*)$` tail would then fail and backtrack through
// the run before it (quadratic). Every tail is `[\s\S]*`, which cannot fail.
const FENCE = /^( {0,3})(`{3,}|~{3,})([\s\S]*)$/;
const HR = /^ {0,3}([-*_])(?:[ \t]*\1){2,}[ \t]*$/;
const QUOTE = /^ {0,3}> ?/;
const LIST = /^( {0,3})([-*+]|\d{1,9}[.)])(?:([ \t]+)([\s\S]*))?$/;
const HEADING = /^ {0,3}(#{1,6})(?:[ \t]|$)/;
const BLANK = /^[ \t]*$/;

interface ListMarker {
  indent: number;
  /** Where the item's content starts (marker plus its spacing). */
  offset: number;
  ordered: boolean;
  /** `-`, `*`, `+`, `.` or `)`: a different one starts a new list. */
  delimiter: string;
  start: number;
  rest: string;
}

function listMarker(line: string): ListMarker | null {
  const match = LIST.exec(line);
  if (!match) return null;
  const indent = match[1]?.length ?? 0;
  const marker = match[2] ?? "";
  const spacing = match[3] ?? "";
  const ordered = marker.length > 1 || /\d/.test(marker);
  // Five or more spaces after the marker: content starts after one of them.
  const gap = spacing.length === 0 ? 1 : spacing.length > 4 ? 1 : spacing.length;
  return {
    indent,
    offset: indent + marker.length + gap,
    ordered,
    delimiter: ordered ? marker.slice(-1) : marker,
    start: ordered ? Number(marker.slice(0, -1)) : 1,
    rest: spacing.length > 4 ? `${spacing.slice(1)}${match[4] ?? ""}` : (match[4] ?? ""),
  };
}

function leadingSpaces(line: string): number {
  let i = 0;
  while (i < line.length && line.charCodeAt(i) === 32) i += 1;
  return i;
}

function fenceOpen(line: string): { indent: number; marker: string; lang?: string } | null {
  const match = FENCE.exec(line);
  if (!match) return null;
  const marker = match[2] ?? "";
  const info = (match[3] ?? "").trim();
  if (marker[0] === "`" && info.includes("`")) return null;
  const lang = info.split(/\s/, 1)[0];
  return { indent: match[1]?.length ?? 0, marker, ...(lang ? { lang } : {}) };
}

function isFenceClose(line: string, marker: string): boolean {
  const trimmed = line.trim();
  if (leadingSpaces(line) > 3 || trimmed.length < marker.length) return false;
  const ch = marker[0];
  for (let i = 0; i < trimmed.length; i += 1) if (trimmed[i] !== ch) return false;
  return true;
}

/** Whether `line` starts a block that interrupts a paragraph. */
// One delimiter cell: dashes with optional colons (the cell is trimmed first).
const DELIMITER_CELL = /^:?-+:?$/;

/**
 * A table row's cells: split on `|` (not `\|`), with the outer pipes dropped
 * and each cell trimmed; `offset` is where the cell's text starts in `line`.
 * An escaped pipe stays `\|` in the cell (the inline parser shows it as `|`),
 * so a cell's text is the source as written and its mentions line up.
 */
function tableCellsAt(line: string): Array<{ text: string; offset: number }> {
  let start = line.length - line.trimStart().length;
  let end = line.trimEnd().length;
  if (line[start] === "|") start += 1;
  if (end > start && line[end - 1] === "|" && line[end - 2] !== "\\") end -= 1;
  const cells: Array<{ text: string; offset: number }> = [];
  let cell = "";
  let from = start;
  const push = (): void => {
    const lead = cell.length - cell.trimStart().length;
    cells.push({ text: cell.trim(), offset: from + lead });
  };
  for (let i = start; i < end; i += 1) {
    const c = line[i];
    if (c === "\\" && line[i + 1] === "|") {
      cell += "\\|";
      i += 1;
    } else if (c === "|") {
      push();
      cell = "";
      from = i + 1;
    } else {
      cell += c;
    }
  }
  push();
  return cells;
}

/** A table cell's inlines with each code span's `\|` shown as `|` (outside code the inline parser already does it). */
function unescapeCodePipes(inlines: Inline[]): Inline[] {
  return inlines.map((inline) => {
    if (inline.t === "code") return inline.v.includes("\\|") ? { t: "code", v: inline.v.replaceAll("\\|", "|") } : inline;
    if (inline.t === "em" || inline.t === "strong" || inline.t === "del" || inline.t === "link" || inline.t === "unlinked") return { ...inline, c: unescapeCodePipes(inline.c) };
    return inline;
  });
}

function tableCells(line: string): string[] {
  return tableCellsAt(line).map((cell) => cell.text);
}

/**
 * Whether `line` and `next` open a table: a header row and a delimiter row
 * (at least one `|`, at most 3 spaces of indent, every cell dashes with
 * optional colons) with as many cells. Linear in the two lines: the cells
 * are split once, never matched by a backtracking pattern.
 */
function tableStart(line: string, next: string | undefined): boolean {
  if (next === undefined || !line.includes("|") || !next.includes("|") || leadingSpaces(next) > 3) return false;
  const delimiters = tableCells(next);
  if (delimiters.length > MAX_TABLE_COLUMNS || 2 * delimiters.length > tableCellBudget || !delimiters.every((cell) => DELIMITER_CELL.test(cell))) return false;
  return tableCells(line).length === delimiters.length;
}

function tableAlign(cell: string): TableAlign {
  const left = cell.startsWith(":");
  const right = cell.endsWith(":");
  return left && right ? "center" : right ? "right" : left ? "left" : null;
}

function interrupts(line: string, depth: number): boolean {
  if (HEADING.test(line) || HR.test(line) || fenceOpen(line)) return true;
  if (depth >= MAX_BLOCK_DEPTH) return false;
  if (QUOTE.test(line)) return true;
  const marker = listMarker(line);
  // As in CommonMark: an empty item, or an ordered list not starting at 1,
  // does not interrupt a paragraph ("2026. was a good year").
  return marker !== null && marker.rest.trim() !== "" && (!marker.ordered || marker.start === 1);
}

/** A heading's text, and where it starts in `line`. */
function headingText(line: string, hashes: number): { text: string; offset: number } {
  const trimmed = line.trimStart();
  const after = trimmed.slice(hashes);
  const offset = line.length - trimmed.length + hashes + (after.length - after.trimStart().length);
  let rest = after.trim();
  // A closing run of `#`, when separated by a space, is not content.
  let end = rest.length;
  while (end > 0 && rest[end - 1] === "#") end -= 1;
  if (end === 0) rest = "";
  else if (end < rest.length && (rest[end - 1] === " " || rest[end - 1] === "\t")) rest = rest.slice(0, end).trimEnd();
  return { text: rest, offset };
}

/**
 * Where mention spans are looked for: the source and its spans (sorted,
 * non-overlapping), or null without mentions.
 */
interface MarkContext {
  source: string;
  spans: readonly MentionSpan[];
}

/**
 * A line's text and the source index its characters map from: `text[k]` is
 * `source[base + k]` for every character after the line's expanded leading
 * tabs (blocks only ever strip prefixes, so this holds for what they keep).
 */
interface Lines {
  text: string[];
  base: number[];
}

/** Splits on `\n`, `\r\n` and `\r`, expanding leading tabs to four spaces each. */
function splitLines(source: string): Lines {
  const lines: Lines = { text: [], base: [] };
  let start = 0;
  for (let k = 0; k <= source.length; k += 1) {
    const c = source[k];
    if (k < source.length && c !== "\n" && c !== "\r") continue;
    const raw = source.slice(start, k);
    let tabs = 0;
    while (tabs < raw.length && raw[tabs] === "\t") tabs += 1;
    lines.text.push(tabs === 0 ? raw : "    ".repeat(tabs) + raw.slice(tabs));
    lines.base.push(start - 3 * tabs);
    if (c === "\r" && source[k + 1] === "\n") k += 1;
    start = k + 1;
  }
  return lines;
}

/** The first index of `spans` whose start is at or after `at`. */
function firstSpanFrom(spans: readonly MentionSpan[], at: number): number {
  let low = 0;
  let high = spans.length;
  while (low < high) {
    const mid = (low + high) >> 1;
    if ((spans[mid] as MentionSpan).start < at) low = mid + 1;
    else high = mid;
  }
  return low;
}

/**
 * The mention spans inside an inline run made of `parts` joined by `\n`
 * (each a line's kept text and its source index), as indexes into that run.
 * A span counts only when it lies inside one part and the part holds exactly
 * the source's text there.
 */
function runMarks(ctx: MarkContext | null, parts: ReadonlyArray<{ text: string; base: number }>): MentionSpan[] | undefined {
  if (ctx === null) return undefined;
  const out: MentionSpan[] = [];
  let at = 0;
  for (const part of parts) {
    const limit = part.base + part.text.length;
    for (let k = firstSpanFrom(ctx.spans, part.base); k < ctx.spans.length; k += 1) {
      const span = ctx.spans[k] as MentionSpan;
      if (span.start >= limit) break;
      if (span.end > limit) continue;
      const from = span.start - part.base;
      const value = ctx.source.slice(span.start, span.end);
      if (part.text.slice(from, from + value.length) === value) out.push({ start: at + from, end: at + from + value.length, agent: span.agent });
    }
    at += part.text.length + 1;
  }
  return out.length > 0 ? out : undefined;
}

/**
 * Parses markdown into blocks. Linear in the input; never throws. `mentions`
 * are the daemon's mention spans as string indexes into `source` (see
 * `mentionSpans`); each becomes a `mention` inline where it is exactly a
 * text run. With `label` (how a mentioned agent is shown), each mention's
 * label is a piece of the post-parse redaction and is kept, redacted, on
 * the inline.
 */
export function parseMarkdown(raw: string, mentions?: readonly MentionSpan[], label?: (agent: AgentRef) => string): Block[] {
  // Access links and board tokens are redacted in the source before any
  // markup is read, so emphasis, code or a table can't split one out of
  // reach. Mention offsets index the source as written, so
  // they move with the redaction.
  const redacted = redactTracked(raw, true);
  const source = redacted.text;
  // A mention whose mapped span no longer reads `@name` (one inside a
  // redacted value) is dropped rather than shown on the wrong text. A handle
  // shaped like a board token (a valid handle) is itself redacted: its span
  // reads as `@name` redacted, `@bat_…`, and stays a mention.
  const moved = mentions
    ?.map((span) => ({ ...span, start: redacted.at(span.start), end: redacted.at(span.end) }))
    .filter((span) => {
      const read = source.slice(span.start, span.end).toLowerCase();
      const handle = `@${span.agent.name.toLowerCase()}`;
      return read === handle || read === redactText(handle);
    });
  const lines = splitLines(source);
  const spans = moved && moved.length > 0 ? [...moved].sort((a, b) => a.start - b.start) : null;
  tableCellBudget = MAX_TABLE_CELLS;
  // And again after parsing (defense in depth): escapes are gone and markup
  // has split the text into pieces by now, so a token written `bat\_…` or
  // broken up by emphasis or code is whole again in the joined text.
  return redactParsed(blocks(lines, 0, spans === null ? null : { source, spans }), label);
}

/**
 * The post-parse redaction pass (PR #90's gate): in each
 * run of inline content (a paragraph, a heading, a table cell) the text of
 * every piece is joined in reading order, the redaction edits are found in
 * the joined text, and each edit is applied to the pieces it spans (the
 * first keeps `…`, the rest lose their part). A link whose `href` would
 * carry a token becomes an unlinked, marked span. Code blocks are redacted
 * as a whole. A mention is read as its source text, or, given `label`, as the
 * label it shows, which is redacted with the run and kept on the inline.
 * A line break inside a run is part of it, so a token wrapped across lines
 * is whole in the joined text; a run never spans two blocks.
 */
function redactParsed(parsed: Block[], label: ((agent: AgentRef) => string) | undefined): Block[] {
  for (const block of parsed) redactBlock(block, label);
  return parsed;
}

function redactBlock(block: Block, label: ((agent: AgentRef) => string) | undefined): void {
  switch (block.t) {
    case "p":
    case "h":
      redactRun(block.c, label);
      return;
    case "pre":
      block.v = redactText(block.v);
      return;
    case "quote":
      for (const inner of block.c) redactBlock(inner, label);
      return;
    case "list":
      for (const item of block.items) for (const inner of item) redactBlock(inner, label);
      return;
    case "table":
      for (const cell of block.head) redactRun(cell, label);
      for (const row of block.rows) for (const cell of row) redactRun(cell, label);
      return;
    case "hr":
      return;
  }
}

/** A piece of text in a run: a text or code inline (or a mention's label) it may change, or a mention it only reads. */
interface Piece {
  node: { v: string };
  fixed: boolean;
}

function redactRun(run: Inline[], label: ((agent: AgentRef) => string) | undefined): void {
  /** The run as the page renders it: text, code, and each mention as shown (its label, or its source). */
  const rendered: Piece[] = [];
  /** The same pieces with the source's `@` back before each label (fixed). */
  const bounded: Piece[] = [];
  /** Each mention's label, as a piece, to write back once the run is redacted. */
  const labels: Array<{ mention: Extract<Inline, { t: "mention" }>; node: { v: string } }> = [];
  const walk = (list: Inline[]): void => {
    list.forEach((inline, i) => {
      if (inline.t === "text" || inline.t === "code") {
        const piece = { node: inline, fixed: false };
        rendered.push(piece);
        bounded.push(piece);
      } else if (inline.t === "mention") {
        if (label === undefined) {
          const piece = { node: { v: inline.v }, fixed: true };
          rendered.push(piece);
          bounded.push(piece);
        } else {
          const node = { v: label(inline.agent) };
          labels.push({ mention: inline, node });
          const piece = { node, fixed: false };
          rendered.push(piece);
          bounded.push({ node: { v: "@" }, fixed: true }, piece);
        }
      } else if (inline.t === "link") {
        // An href that would carry a token: not a link (its label is redacted below).
        const unlinked = accessLink(inline.href) || shownTarget(inline.href) !== inline.href.trim();
        if (unlinked) list[i] = { t: "unlinked", c: inline.c };
        walk(inline.c);
      } else walk(inline.c);
    });
  };
  walk(run);
  // Scanned as rendered (PR #106 gate): a code span and a label after it can
  // join into a token on the page, so no character the page doesn't render
  // goes between them. Then scanned again with the source's `@` before each
  // label (PR #106 review run 1): a token that ends right before a mention
  // whose label starts with a letter is a token in the source. Both sweeps
  // change the same pieces, so the second sees what the first redacted.
  redactPieces(rendered);
  if (labels.length > 0) redactPieces(bounded);
  for (const { mention, node } of labels) mention.label = node.v;
}

/** One redaction sweep over a run's pieces, joined: changeable pieces are rebuilt; fixed ones only read. */
function redactPieces(pieces: Piece[]): void {
  const joined = pieces.map((p) => p.node.v).join("");
  // Where each piece starts in the joined text: a Markdown boundary (a code
  // span, emphasis) that the page draws, so a token that starts or ends at
  // one stands alone there, as at a space (the #148 gate, Codex 1: `see` then
  // a code span `ba`, U+200B, `t_…`). A letter right next to a token inside
  // one piece still makes the run no token.
  const edges = new Set<number>();
  let at = 0;
  for (const piece of pieces) {
    if (at > 0) edges.add(at);
    at += piece.node.v.length;
  }
  const edits = mayRedact(joined) ? redactEdits(joined, edges, true) : [];
  // One ordered sweep over pieces and edits (both in text order, edits
  // merged and disjoint): each piece is rebuilt once, from the edits that
  // overlap it, so the work is linear in pieces plus edits. An edit keeps
  // `…` in the piece where it starts; the pieces it runs on into lose their
  // part. Mentions are read, never changed; their labels are, like text.
  let k = 0;
  let from = 0;
  for (const piece of edits.length > 0 ? pieces : []) {
    if (work.on) work.steps += 1;
    const text = piece.node.v;
    const to = from + text.length;
    while (k < edits.length && (edits[k] as Edit).start + (edits[k] as Edit).removed <= from) k += 1;
    if (!piece.fixed) {
      let cursor = from;
      let out = "";
      for (let j = k; j < edits.length; j += 1) {
        if (work.on) work.steps += 1;
        const e = edits[j] as Edit;
        if (e.start >= to) break;
        const cutFrom = Math.max(e.start, from);
        out += text.slice(cursor - from, cutFrom - from) + (e.start >= from ? "…" : "");
        cursor = Math.min(e.start + e.removed, to);
      }
      piece.node.v = out + text.slice(cursor - from);
    }
    from = to;
  }
}

function blocks(input: Lines, depth: number, ctx: MarkContext | null): Block[] {
  const lines = input.text;
  const bases = input.base;
  const out: Block[] = [];
  let i = 0;
  while (i < lines.length) {
    if (work.on) work.steps += 1;
    const line = lines[i] ?? "";
    if (BLANK.test(line)) {
      i += 1;
      continue;
    }
    const fence = fenceOpen(line);
    if (fence) {
      const body: string[] = [];
      i += 1;
      while (i < lines.length && !isFenceClose(lines[i] ?? "", fence.marker)) {
        const content = lines[i] ?? "";
        body.push(content.slice(Math.min(fence.indent, leadingSpaces(content))));
        i += 1;
      }
      i += 1; // The closing fence, or past the end.
      out.push({ t: "pre", v: body.join("\n"), ...(fence.lang ? { lang: fence.lang } : {}) });
      continue;
    }
    const heading = HEADING.exec(line);
    if (heading) {
      const level = heading[1]?.length ?? 1;
      const { text, offset } = headingText(line, level);
      out.push({ t: "h", level, c: parseInline(text, runMarks(ctx, [{ text, base: (bases[i] ?? 0) + offset }])) });
      i += 1;
      continue;
    }
    if (tableStart(line, lines[i + 1])) {
      const align = tableCells(lines[i + 1] ?? "").map(tableAlign);
      // Cells parse their inlines with the row's mention spans, like a paragraph;
      // a `\|` the cell kept shows as `|` in a code span too, as in GitHub's tables.
      const fit = (row: number): Inline[][] => {
        const cells = tableCellsAt(lines[row] ?? "");
        return align.map((_, column) => {
          const cell = cells[column];
          if (cell === undefined) return [];
          return unescapeCodePipes(parseInline(cell.text, runMarks(ctx, [{ text: cell.text, base: (bases[row] ?? 0) + cell.offset }])));
        });
      };
      const head = fit(i);
      tableCellBudget -= align.length;
      const rows: Inline[][][] = [];
      i += 2;
      // Rows run to a blank line, a line without a pipe, another block, or the document's cell cap.
      while (i < lines.length && tableCellBudget >= align.length) {
        const row = lines[i] ?? "";
        if (BLANK.test(row) || !row.includes("|") || interrupts(row, depth)) break;
        rows.push(fit(i));
        tableCellBudget -= align.length;
        i += 1;
      }
      out.push({ t: "table", align, head, rows });
      continue;
    }
    if (HR.test(line)) {
      out.push({ t: "hr" });
      i += 1;
      continue;
    }
    if (depth < MAX_BLOCK_DEPTH && QUOTE.test(line)) {
      const inner: Lines = { text: [], base: [] };
      let lazy = false;
      while (i < lines.length) {
        const next = lines[i] ?? "";
        if (QUOTE.test(next)) {
          const content = next.replace(QUOTE, "");
          inner.text.push(content);
          inner.base.push((bases[i] ?? 0) + next.length - content.length);
          lazy = !BLANK.test(content);
        } else if (lazy && !BLANK.test(next) && !interrupts(next, depth)) {
          inner.text.push(next);
          inner.base.push(bases[i] ?? 0);
        } else {
          break;
        }
        i += 1;
      }
      out.push({ t: "quote", c: blocks(inner, depth + 1, ctx) });
      continue;
    }
    const marker = depth < MAX_BLOCK_DEPTH ? listMarker(line) : null;
    if (marker) {
      const items: Block[][] = [];
      let current: ListMarker | null = marker;
      while (current) {
        const item: Lines = { text: [current.rest], base: [(bases[i] ?? 0) + current.offset] };
        const push = (text: string, base: number): void => {
          item.text.push(text);
          item.base.push(base);
        };
        let blankRun = false;
        let lazy = current.rest.trim() !== "";
        i += 1;
        let next: ListMarker | null = null;
        while (i < lines.length) {
          const text = lines[i] ?? "";
          if (BLANK.test(text)) {
            push("", 0);
            blankRun = true;
            lazy = false;
            i += 1;
            continue;
          }
          if (leadingSpaces(text) >= current.offset) {
            push(text.slice(current.offset), (bases[i] ?? 0) + current.offset);
            blankRun = false;
            lazy = true;
            i += 1;
            continue;
          }
          const sibling = listMarker(text);
          if (sibling && sibling.ordered === current.ordered && sibling.delimiter === current.delimiter && !HR.test(text)) {
            next = sibling;
            break;
          }
          if (!blankRun && lazy && !interrupts(text, depth)) {
            push(text, bases[i] ?? 0);
            i += 1;
            continue;
          }
          break;
        }
        while (item.text.length > 0 && BLANK.test(item.text[item.text.length - 1] ?? "")) {
          item.text.pop();
          item.base.pop();
        }
        items.push(blocks(item, depth + 1, ctx));
        current = next;
      }
      out.push({ t: "list", ordered: marker.ordered, start: marker.start, items });
      continue;
    }
    // A paragraph: lines up to a blank line or a block that interrupts it.
    const parts: Array<{ text: string; base: number }> = [];
    const keep = (raw: string, base: number): void => {
      const start = raw.trimStart();
      parts.push({ text: start.trimEnd(), base: base + raw.length - start.length });
    };
    keep(line, bases[i] ?? 0);
    i += 1;
    while (i < lines.length) {
      const next = lines[i] ?? "";
      if (BLANK.test(next) || interrupts(next, depth) || tableStart(next, lines[i + 1])) break;
      keep(next, bases[i] ?? 0);
      i += 1;
    }
    out.push({ t: "p", c: parseInline(parts.map((part) => part.text).join("\n"), runMarks(ctx, parts)) });
  }
  return out;
}

// ---- Inlines ------------------------------------------------------------------

/** A working list entry: a finished inline, a delimiter run or a `[`. */
interface Entry {
  prev: Entry | null;
  next: Entry | null;
  inline: Inline | null;
  /** Nesting depth of `inline`. */
  depth: number;
  // A delimiter run (`*`, `_`, `~~`).
  ch?: string;
  /** Push order on the delimiter stack, so a look-back floor survives removals. */
  order?: number;
  count?: number;
  open?: boolean;
  close?: boolean;
  dprev?: Entry | null;
  dnext?: Entry | null;
  // A link or image opener.
  bracket?: "[" | "![";
  /** Source index of the opener. */
  src?: number;
  /** The delimiter stack top when the bracket was pushed. */
  dbottom?: Entry | null;
}

const PUNCTUATION = /[!-/:-@[-`{-~\p{P}\p{S}]/u;
const WHITESPACE = /\s/;
const ESCAPABLE = /[!-/:-@[-`{-~]/;
// Characters where the plain-text scan stops.
const SPECIAL = new Set(["\\", "`", "*", "_", "~", "[", "]", "!", "<", "h", "H", "/", "#", "\n"]);
const AUTOLINK = /<([a-zA-Z][a-zA-Z0-9+.-]{1,31}:[^<>\u0000- ]*)>/y;
const EMAIL = /<([a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*)>/y;
const BARE_URL = /https?:\/\//iy;
const TRAILING = new Set([".", ",", ":", ";", "!", "?", "'", '"', "*", "_", "~"]);

/** Whether `c` is a space or a tab. */
function isBlank(c: string | undefined): boolean {
  return c === " " || c === "\t";
}

/**
 * Converts the mentions in link text to plain text (a link is one target;
 * a mention inside it is not a second one), merging text runs again.
 */
function plainMentions(inlines: readonly Inline[]): Inline[] {
  const out: Inline[] = [];
  for (const inline of inlines) {
    if (inline.t === "mention") pushInline(out, { t: "text", v: inline.v });
    else if (inline.t === "em" || inline.t === "strong" || inline.t === "del" || inline.t === "link" || inline.t === "unlinked") pushInline(out, { ...inline, c: plainMentions(inline.c) });
    else pushInline(out, inline);
  }
  return out;
}

/**
 * Parses inline markdown (one paragraph or heading). Linear in the input.
 * `marks` (sorted, non-overlapping indexes into `s`) are mention spans: each
 * one reached as plain text becomes a `mention` inline.
 */
export function parseInline(s: string, marks?: readonly MentionSpan[]): Inline[] {
  let head: Entry | null = null;
  let tail: Entry | null = null;
  /** Top of the delimiter stack (delimiter runs only). */
  let dtop: Entry | null = null;
  let pushed = 0;
  const brackets: Entry[] = [];
  /** Brackets below this index may not open a link (no links in links). */
  let inactiveBelow = 0;
  /** Bare URLs are not looked for before this index (a failed candidate's run). */
  let noUrlBefore = 0;
  /** Like `noUrlBefore`, for relative candidates (`/`, `#`). */
  let noRelativeBefore = 0;
  /**
   * A bare link's extent from `start`: `run` ends at whitespace, `<`, `>`, `[`
   * or `]`; `end` drops trailing punctuation and unbalanced closing parens.
   */
  const urlRun = (start: number): { run: number; end: number } => {
    let end = start;
    while (end < s.length && !/[\s<>[\]]/.test(s[end] ?? "")) end += 1;
    const run = end;
    let parens = 0;
    for (let k = start; k < end; k += 1) {
      if (s[k] === "(") parens += 1;
      else if (s[k] === ")") parens -= 1;
    }
    while (end > start) {
      const last = s[end - 1] ?? "";
      if (TRAILING.has(last)) end -= 1;
      else if (last === ")" && parens < 0) {
        end -= 1;
        parens += 1;
      } else break;
    }
    return { run, end };
  };
  /**
   * Pending plain text, as chunks: joined once when flushed, so trimming
   * before a line break never re-scans or copies text already collected.
   */
  const buffer: string[] = [];

  const append = (entry: Entry): Entry => {
    entry.prev = tail;
    entry.next = null;
    if (tail) tail.next = entry;
    else head = entry;
    tail = entry;
    return entry;
  };
  const entry = (inline: Inline | null, depth = 0): Entry => ({ prev: null, next: null, inline, depth });
  const flush = (): void => {
    if (buffer.length === 0) return;
    const text = buffer.join("");
    buffer.length = 0;
    if (text !== "") append(entry({ t: "text", v: text }));
  };
  /** Drops trailing spaces and tabs from the pending text (before a line break). */
  const trimBuffer = (): void => {
    while (buffer.length > 0) {
      const last = buffer[buffer.length - 1] ?? "";
      let end = last.length;
      while (end > 0 && isBlank(last[end - 1])) end -= 1;
      if (end > 0) {
        if (end < last.length) buffer[buffer.length - 1] = last.slice(0, end);
        return;
      }
      buffer.pop();
    }
  };
  const unlink = (e: Entry): void => {
    if (e.prev) e.prev.next = e.next;
    else head = e.next;
    if (e.next) e.next.prev = e.prev;
    else tail = e.prev;
  };
  const insertAfter = (at: Entry, e: Entry): void => {
    e.prev = at;
    e.next = at.next;
    if (at.next) at.next.prev = e;
    else tail = e;
    at.next = e;
  };
  const removeDelimiter = (d: Entry): void => {
    if (d.dprev) d.dprev.dnext = d.dnext ?? null;
    if (d.dnext) d.dnext.dprev = d.dprev ?? null;
    else dtop = d.dprev ?? null;
  };
  /** The inline an entry stands for in the output (delimiters left over are text). */
  const asInline = (e: Entry): Inline | null => {
    if (e.inline) return e.inline;
    if (e.ch !== undefined) return (e.count ?? 0) > 0 ? { t: "text", v: e.ch.repeat(e.count ?? 0) } : null;
    if (e.bracket) return { t: "text", v: e.bracket };
    return null;
  };
  /** Detaches the entries strictly between `from` and `to` and returns them as inlines. */
  const collect = (from: Entry | null, to: Entry | null): { inlines: Inline[]; depth: number } => {
    const inlines: Inline[] = [];
    let depth = 0;
    let e = from ? from.next : head;
    while (e && e !== to) {
      if (work.on) work.steps += 1;
      const next: Entry | null = e.next;
      const inline = asInline(e);
      if (inline) {
        pushInline(inlines, inline);
        depth = Math.max(depth, e.depth);
      }
      unlink(e);
      e = next;
    }
    return { inlines, depth };
  };

  // Backtick runs, indexed once by length: a code span's closer is the next
  // run of the same length, found with a pointer that only moves forward.
  let runs: Map<number, { starts: number[]; at: number }> | null = null;
  const closingRun = (from: number, length: number): number => {
    if (runs === null) {
      runs = new Map();
      for (let k = 0; k < s.length; ) {
        if (s[k] !== "`") {
          k += 1;
          continue;
        }
        let end = k;
        while (end < s.length && s[end] === "`") end += 1;
        const list = runs.get(end - k) ?? { starts: [], at: 0 };
        list.starts.push(k);
        runs.set(end - k, list);
        k = end;
      }
    }
    const list = runs.get(length);
    if (!list) return -1;
    while (list.at < list.starts.length && (list.starts[list.at] ?? 0) < from) list.at += 1;
    return list.starts[list.at] ?? -1;
  };

  const processEmphasis = (bottom: Entry | null): void => {
    // Stack positions are compared by push order: an entry removed from the
    // stack still bounds the look-back (CommonMark's "openers bottom").
    const bottomOrder = bottom?.order ?? -1;
    const above = (d: Entry | null | undefined, floor: number): d is Entry => !!d && (d.order ?? -1) > floor;
    const openersBottom = new Map<string, number>();
    // The first delimiter above `bottom`.
    let current: Entry | null = above(dtop, bottomOrder) ? dtop : null;
    while (current && above(current.dprev, bottomOrder)) {
      if (work.on) work.steps += 1;
      current = current.dprev ?? null;
    }
    while (current) {
      if (work.on) work.steps += 1;
      if (!current.close) {
        current = current.dnext ?? null;
        continue;
      }
      const ch = current.ch ?? "";
      const floor = openersBottom.get(ch) ?? bottomOrder;
      let opener: Entry | null = current.dprev ?? null;
      while (above(opener, floor) && !(opener.ch === ch && opener.open)) {
        if (work.on) work.steps += 1;
        opener = opener.dprev ?? null;
      }
      if (above(opener, floor)) {
        const use = ch === "~" ? 2 : (current.count ?? 0) >= 2 && (opener.count ?? 0) >= 2 ? 2 : 1;
        const inside = collect(opener, current);
        const depth = inside.depth + 1;
        const literal = ch.repeat(use);
        if (depth > MAX_INLINE_DEPTH) {
          // Too deep: this level is plain text (its content's text and its
          // delimiters), one entry, so outer levels never re-walk it.
          insertAfter(opener, entry({ t: "text", v: literal + inlineText(inside.inlines) + literal }, 0));
        } else {
          const t = ch === "~" ? "del" : use === 2 ? "strong" : "em";
          insertAfter(opener, entry({ t, c: inside.inlines }, depth));
        }
        // Delimiters between the two are consumed as text.
        opener.dnext = current;
        current.dprev = opener;
        opener.count = (opener.count ?? 0) - use;
        current.count = (current.count ?? 0) - use;
        if (opener.count === 0) {
          removeDelimiter(opener);
          unlink(opener);
        }
        if (current.count === 0) {
          const next: Entry | null = current.dnext ?? null;
          removeDelimiter(current);
          unlink(current);
          current = next;
        }
      } else {
        openersBottom.set(ch, Math.max(bottomOrder, current.dprev?.order ?? -1));
        const next: Entry | null = current.dnext ?? null;
        if (!current.open) removeDelimiter(current);
        current = next;
      }
    }
    // Unmatched delimiters above `bottom` leave the stack and stay as text.
    while (above(dtop, bottomOrder)) removeDelimiter(dtop);
  };

  /** Parses `(dest "title")` at `start` (just after `]`); stops at brackets, so each scan is local. */
  const linkTarget = (start: number): { href: string; end: number } | null => {
    if (s[start] !== "(") return null;
    let k = start + 1;
    while (k < s.length && (s[k] === " " || s[k] === "\t" || s[k] === "\n")) k += 1;
    let href = "";
    if (s[k] === "<") {
      const from = k + 1;
      k = from;
      while (k < s.length && s[k] !== ">" && s[k] !== "<" && s[k] !== "\n" && s[k] !== "[" && s[k] !== "]") k += 1;
      if (s[k] !== ">") return null;
      href = s.slice(from, k);
      k += 1;
    } else {
      const from = k;
      let parens = 0;
      while (k < s.length) {
        const c = s[k] ?? "";
        if (c === "[" || c === "]" || WHITESPACE.test(c) || c.charCodeAt(0) < 32) break;
        if (c === "\\" && k + 1 < s.length && ESCAPABLE.test(s[k + 1] ?? "")) {
          k += 2;
          continue;
        }
        if (c === "(") {
          parens += 1;
          if (parens > 32) return null;
        } else if (c === ")") {
          if (parens === 0) break;
          parens -= 1;
        }
        k += 1;
      }
      if (parens !== 0) return null;
      href = s.slice(from, k).replace(/\\([!-/:-@[-`{-~])/g, "$1");
    }
    const beforeTitle = k;
    while (k < s.length && (s[k] === " " || s[k] === "\t" || s[k] === "\n")) k += 1;
    const quote = s[k];
    if (k > beforeTitle && (quote === '"' || quote === "'" || quote === "(")) {
      const closer = quote === "(" ? ")" : quote;
      k += 1;
      while (k < s.length && s[k] !== closer) {
        if (s[k] === "[" || s[k] === "]") return null;
        if (s[k] === "\\") k += 1;
        k += 1;
      }
      if (s[k] !== closer) return null;
      k += 1;
      while (k < s.length && (s[k] === " " || s[k] === "\t" || s[k] === "\n")) k += 1;
    }
    if (s[k] !== ")") return null;
    return { href, end: k + 1 };
  };

  const isPunct = (c: string | undefined): boolean => c !== undefined && PUNCTUATION.test(c);
  const isSpace = (c: string | undefined): boolean => c === undefined || WHITESPACE.test(c);

  /** The next mark at or after `pos` (marks a construct skipped over are passed by). */
  let mark = 0;
  const markList = marks ?? [];
  let pos = 0;
  while (pos < s.length) {
    if (work.on) work.steps += 1;
    while (mark < markList.length && (markList[mark] as MentionSpan).start < pos) mark += 1;
    const next = markList[mark];
    if (next !== undefined && next.start === pos && next.end > pos && next.end <= s.length) {
      flush();
      append(entry({ t: "mention", v: s.slice(next.start, next.end), agent: next.agent }));
      pos = next.end;
      mark += 1;
      continue;
    }
    const c = s[pos] ?? "";
    if (!SPECIAL.has(c)) {
      // Plain text runs up to the next special character or mark.
      const limit = next !== undefined ? Math.min(next.start, s.length) : s.length;
      let end = pos + 1;
      while (end < limit && !SPECIAL.has(s[end] ?? "")) end += 1;
      buffer.push(s.slice(pos, end));
      pos = end;
      continue;
    }
    switch (c) {
      case "\\": {
        const next = s[pos + 1];
        if (next !== undefined && ESCAPABLE.test(next)) {
          buffer.push(next);
          pos += 2;
        } else if (next === "\n") {
          buffer.push("\n");
          pos += 2;
        } else {
          buffer.push("\\");
          pos += 1;
        }
        break;
      }
      case "\n": {
        trimBuffer();
        buffer.push("\n");
        pos += 1;
        while (s[pos] === " " || s[pos] === "\t") pos += 1;
        break;
      }
      case "`": {
        let end = pos;
        while (end < s.length && s[end] === "`") end += 1;
        const length = end - pos;
        const closer = closingRun(end, length);
        if (closer < 0) {
          buffer.push(s.slice(pos, end));
          pos = end;
          break;
        }
        let code = s.slice(end, closer).replace(/\n/g, " ");
        if (code.length > 1 && code[0] === " " && code[code.length - 1] === " " && code.trim() !== "") code = code.slice(1, -1);
        flush();
        append(entry({ t: "code", v: code }));
        pos = closer + length;
        break;
      }
      case "*":
      case "_":
      case "~": {
        let end = pos;
        while (end < s.length && s[end] === c) end += 1;
        const length = end - pos;
        const before = pos > 0 ? s[pos - 1] : undefined;
        const after = s[end];
        const left = !isSpace(after) && (!isPunct(after) || isSpace(before) || isPunct(before));
        const right = !isSpace(before) && (!isPunct(before) || isSpace(after) || isPunct(after));
        let open = left;
        let close = right;
        if (c === "_") {
          open = left && (!right || isPunct(before));
          close = right && (!left || isPunct(after));
        }
        if ((c === "~" && length !== 2) || (!open && !close)) {
          buffer.push(s.slice(pos, end));
          pos = end;
          break;
        }
        flush();
        const d = append(entry(null));
        d.ch = c;
        d.count = length;
        d.open = open;
        d.close = close;
        d.order = pushed++;
        d.dprev = dtop;
        d.dnext = null;
        if (dtop) dtop.dnext = d;
        dtop = d;
        pos = end;
        break;
      }
      case "!": {
        if (s[pos + 1] !== "[") {
          buffer.push("!");
          pos += 1;
          break;
        }
        flush();
        const b = append(entry(null));
        b.bracket = "![";
        b.src = pos;
        b.dbottom = dtop;
        brackets.push(b);
        pos += 2;
        break;
      }
      case "[": {
        flush();
        const b = append(entry(null));
        b.bracket = "[";
        b.src = pos;
        b.dbottom = dtop;
        brackets.push(b);
        pos += 1;
        break;
      }
      case "]": {
        const opener = brackets[brackets.length - 1];
        const target = opener && brackets.length - 1 >= inactiveBelow ? linkTarget(pos + 1) : null;
        if (!opener || !target) {
          if (opener) {
            brackets.pop();
            inactiveBelow = Math.min(inactiveBelow, brackets.length);
            opener.inline = { t: "text", v: opener.bracket ?? "[" };
          }
          buffer.push("]");
          pos += 1;
          break;
        }
        flush();
        processEmphasis(opener.dbottom ?? null);
        const inside = collect(opener, null);
        const href = safeHref(target.href);
        // Links never nest: an inner autolink keeps only its text; a mention in link text is text.
        const children = plainMentions(inside.inlines.flatMap((inline) => (inline.t === "link" ? inline.c : [inline])));
        const depth = inside.depth + 1;
        if (href === null && accessLink(target.href)) {
          // Its label (as plain text past the nesting cap), or with none its redacted destination: never the source.
          const label: Inline[] = children.length === 0 ? [{ t: "text", v: shownTarget(target.href) }] : depth > MAX_INLINE_DEPTH ? [{ t: "text", v: inlineText(children) }] : children;
          opener.inline = { t: "unlinked", c: label };
          opener.depth = label === children ? depth : 1;
        } else if (href === null || depth > MAX_INLINE_DEPTH) {
          opener.inline = { t: "text", v: s.slice(opener.src ?? pos, target.end) };
          opener.depth = 0;
        } else {
          opener.inline = { t: "link", href, c: children.length > 0 ? children : [{ t: "text", v: href }] };
          opener.depth = depth;
        }
        delete opener.bracket;
        brackets.pop();
        if (opener.inline.t === "link" || opener.inline.t === "unlinked") inactiveBelow = brackets.length;
        else inactiveBelow = Math.min(inactiveBelow, brackets.length);
        pos = target.end;
        break;
      }
      case "<": {
        AUTOLINK.lastIndex = pos;
        EMAIL.lastIndex = pos;
        const url = AUTOLINK.exec(s);
        const email = url ? null : EMAIL.exec(s);
        const match = url ?? email;
        if (!match) {
          buffer.push("<");
          pos += 1;
          break;
        }
        const text = match[1] ?? "";
        const href = safeHref(email ? `mailto:${text}` : text);
        if (href === null && !email && accessLink(text)) {
          flush();
          append(entry({ t: "unlinked", c: [{ t: "text", v: shownTarget(text) }] }, 1));
        } else if (href === null) {
          buffer.push(match[0]);
        } else {
          flush();
          append(entry({ t: "link", href, c: [{ t: "text", v: text }] }, 1));
        }
        pos += match[0].length;
        break;
      }
      default: {
        const before = pos > 0 ? s[pos - 1] : undefined;
        const boundary = before === undefined || LINK_BOUNDARY.test(before);
        if (c === "/" || c === "#") {
          // A relative access link at a word boundary (`/#token=`, `#/b/x&token=`): redacted, never its token.
          // A failed candidate skips only the relative candidates in its run, so it never hides a later URL.
          const { run, end } = boundary && pos >= noRelativeBefore ? urlRun(pos) : { run: pos, end: pos };
          const text = s.slice(pos, end);
          if (end > pos && accessLink(text)) {
            flush();
            append(entry({ t: "unlinked", c: [{ t: "text", v: shownTarget(text) }] }, 1));
            pos = end;
            break;
          }
          noRelativeBefore = Math.max(noRelativeBefore, run);
          buffer.push(c);
          pos += 1;
          break;
        }
        // `h`/`H`: a bare http(s) URL at a word boundary.
        BARE_URL.lastIndex = pos;
        if (pos < noUrlBefore || !boundary || !BARE_URL.test(s)) {
          buffer.push(c);
          pos += 1;
          break;
        }
        const { run, end } = urlRun(pos);
        const text = s.slice(pos, end);
        const href = safeHref(text);
        if (href === null && BARE_URL.lastIndex < end && accessLink(text)) {
          flush();
          append(entry({ t: "unlinked", c: [{ t: "text", v: shownTarget(text) }] }, 1));
          pos = end;
          break;
        }
        if (href === null || BARE_URL.lastIndex >= end) {
          // No other candidate in this run is tried: each would scan to the
          // same end again (quadratic on adversarial input).
          noUrlBefore = run;
          buffer.push(c);
          pos += 1;
          break;
        }
        flush();
        append(entry({ t: "link", href, c: [{ t: "text", v: text }] }, 1));
        pos = end;
        break;
      }
    }
  }
  flush();
  for (const b of brackets) b.inline = { t: "text", v: b.bracket ?? "[" };
  processEmphasis(null);
  return collect(null, null).inlines;
}

function pushInline(into: Inline[], inline: Inline): void {
  const last = into[into.length - 1];
  if (inline.t === "text" && last?.t === "text") {
    into[into.length - 1] = { t: "text", v: last.v + inline.v };
  } else {
    into.push(inline);
  }
}

/**
 * The text `raw` shows once rendered: each block's text,
 * redacted as `parseMarkdown` redacts it, one block to a line, with no
 * Markdown syntax. For plain-text excerpts of Markdown (the board activity's
 * comments and questions), so an excerpt shows what the rendered text shows,
 * and a token the renderer hides (wrapped onto a quote's next line, split by
 * markup) is hidden there too.
 */
export function markdownText(raw: string): string {
  const lines: string[] = [];
  const walk = (list: readonly Block[]): void => {
    for (const block of list) {
      if (block.t === "p" || block.t === "h") lines.push(inlineText(block.c));
      else if (block.t === "pre") lines.push(block.v);
      else if (block.t === "quote") walk(block.c);
      else if (block.t === "list") for (const item of block.items) walk(item);
      else if (block.t === "table") for (const row of [block.head, ...block.rows]) lines.push(row.map(inlineText).join(" "));
    }
  };
  walk(parseMarkdown(raw));
  // The text as it is put together, scanned once more: two blocks join with
  // one line break, which a token can cross (G2-5).
  return redactText(lines.join("\n"));
}

/** The plain text of inlines (link text, code), for labels and tests. */
export function inlineText(inlines: readonly Inline[]): string {
  let out = "";
  for (const inline of inlines) out += inline.t === "text" || inline.t === "code" || inline.t === "mention" ? inline.v : inlineText(inline.c);
  return out;
}

