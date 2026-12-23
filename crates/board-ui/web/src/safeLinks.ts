// Which links are safe to make clickable, and which would hand an access
// token to this page's daemon: `safeHref` for anchors,
// `accessLink`/`shownTarget`/`redactText` to show such a link with no token.
// Kept apart from the Markdown parser so plain-text surfaces in the first
// load (a card's waiting chip, the inbox) redact without pulling the parser
// in; `markdown.ts` re-exports it.
import { createSignal } from "solid-js";
import { scanTokens } from "./linkToken";
import { MAX_NAME, MAX_VALUE } from "./tokenEntityLimits";
import { work } from "./workMeter";

const SAFE_PREFIX = /^(?:https?:\/\/|mailto:)/i;
const SAFE_PROTOCOLS = new Set(["http:", "https:", "mailto:"]);
// eslint-disable-next-line no-control-regex
const UNSAFE_CHAR = /[\u0000- \u007f]/;

/**
 * The hosts the daemon answers for on its port, over `http:` only: its Host
 * allowlist (board-http's `security_error`; any other Host gets 421, so a
 * link to it signs no one in). `new URL` has already normalised a host, so
 * `LOCALHOST`, `127.1`, `2130706433`, `127.0.0.1.` and `[0:0:0:0:0:0:0:1]`
 * arrive as one of these; `localhost.` keeps its dot and is refused.
 */
const DAEMON_HOSTS = new Set(["127.0.0.1", "localhost", "[::1]"]);

/** The port a URL or location uses, its scheme's default when none is written. */
function portOf(url: { port: string; protocol: string }): string {
  return url.port || (url.protocol === "https:" ? "443" : "80");
}

/**
 * Whether `url` would hand an access token to this page's daemon: this
 * page's origin, or `http:` with a host the daemon answers for
 * (`DAEMON_HOSTS`) on this page's port, and a `token=` parameter in its query
 * or fragment in a spelling `linkToken.ts` finds (encoded keys and
 * separators, `&amp;`, any case). Following such a link would sign whoever
 * clicks it in as the token's agent.
 */
function carriesToken(url: URL, raw: string): boolean {
  if (tokenRanges(raw).length === 0 && scanTokens(url.search.slice(1)).found.length === 0 && scanTokens(url.hash.slice(1)).found.length === 0) return false;
  const here = (globalThis as { location?: Location }).location;
  if (here === undefined || typeof here.origin !== "string") return false;
  if (url.origin === here.origin) return true;
  return url.protocol === "http:" && DAEMON_HOSTS.has(url.hostname) && portOf(url) === portOf(here);
}

/**
 * Every token parameter's value in `raw`'s query and fragment, as written,
 * as exact ranges in `raw` (split where the URL parser splits: the first
 * `#`, then the first `?` before it). `scanTokens` is the one scanner: what
 * it recognises is exactly what is redacted (PR #90's gate).
 */
function tokenRanges(raw: string): Array<{ start: number; end: number }> {
  const hashAt = raw.indexOf("#");
  const head = hashAt < 0 ? raw : raw.slice(0, hashAt);
  const queryAt = head.indexOf("?");
  const ranges: Array<{ start: number; end: number }> = [];
  const scan = (part: string, at: number): void => {
    for (const found of scanTokens(part).found) ranges.push({ start: at + found.start, end: at + found.end });
  };
  if (queryAt >= 0) scan(head.slice(queryAt + 1), queryAt + 1);
  if (hashAt >= 0) scan(raw.slice(hashAt + 1), hashAt + 1);
  return ranges;
}

/** `raw` as a URL a link may use (`http:`, `https:`, `mailto:`, no whitespace or control characters), or null. */
function parseSafe(raw: string): URL | null {
  const href = raw.trim();
  if (!SAFE_PREFIX.test(href) || UNSAFE_CHAR.test(href)) return null;
  try {
    const url = new URL(href);
    return SAFE_PROTOCOLS.has(url.protocol) ? url : null;
  } catch {
    return null;
  }
}

/**
 * The target a link may navigate to, or null: only `http:`, `https:` and
 * `mailto:` URLs, with no whitespace or control characters anywhere (which
 * browsers would strip, e.g. `java\tscript:`), and never one that carries
 * an access token to this page's daemon (`carriesToken`).
 */
export function safeHref(raw: string): string | null {
  const url = parseSafe(raw);
  return url === null || carriesToken(url, raw.trim()) ? null : raw.trim();
}

/** A relative reference (`/…`, `#…`, `//host…`) resolved against this page's origin, or null. */
/** How a relative reference starts: `/`, `#`, `?`, `./` or `../` (resolved against this page). */
const RELATIVE_START = /^(?:[/#?]|\.\.?\/)/;

function parseRelative(raw: string): URL | null {
  const href = raw.trim();
  const here = (globalThis as { location?: Location }).location;
  if (!RELATIVE_START.test(href) || UNSAFE_CHAR.test(href) || typeof here?.origin !== "string") return null;
  try {
    return new URL(href, `${here.origin}/`);
  } catch {
    return null;
  }
}

/**
 * Whether `raw` is an access link to this page's daemon (`carriesToken`),
 * absolute or relative (`/#token=`, `#/b/x&token=`): never a link, and its
 * token never shown.
 */
export function accessLink(raw: string): boolean {
  const url = parseSafe(raw) ?? parseRelative(raw);
  return url !== null && carriesToken(url, raw.trim());
}

/** The title of an access link shown unlinked, in Markdown and on item link chips. */
export const UNLINKED_TITLE = "Sign-in link removed";

/**
 * One optional line break inside a token wrapped across lines:
 * a soft break, a `\` hard break, CRLF or a lone CR. Only one, and the
 * token must go on right after it, so a blank line (a new paragraph) never
 * joins two blocks' text into a token.
 */
const BREAK = String.raw`(?:\\?(?:\r\n|\r|\n))?`;

/**
 * A token in `board`'s own format (`bat_` and 52 base32 characters, any
 * case), looked for in the percent-decoded text, also wrapped across lines
 * (`BREAK` between any two of its characters), also with its underscore
 * escaped as Markdown (`bat\_`, as generated wait text has it since #110,
 * shown as written in the waiting chip's label). Group 1 is the `bat_` prefix
 * that redaction keeps. Linear: each optional break is one character class
 * away from failing. A token stands alone: no letter or digit right before
 * or after it, unless an invisible character was left out between them
 * (`tokenMatches` checks this on the view).
 */
const BOARD_TOKEN = new RegExp(String.raw`(b${BREAK}a${BREAK}t${BREAK}\\?_${BREAK})(?:[a-z2-7]${BREAK}){51}[a-z2-7]`, "gi");

/**
 * A token in the Markdown reading (the daemon's
 * `Reading::Markdown`): `bat`, an optional shown backslash, and the 52
 * characters, with a left-out mark run that holds an underscore (`View.under`)
 * between them (`tokenMatches` checks it in group 2's span). Groups 1 and 2
 * are the prefix that redaction keeps.
 */
const MARKDOWN_TOKEN = new RegExp(String.raw`(b${BREAK}a${BREAK}t(?:${BREAK}\\)?)(${BREAK})(?:[a-z2-7]${BREAK}){51}[a-z2-7]`, "gi");

/** A letter or digit: next to a token, it makes the run no token. */
const WORD_CHAR = /[a-z0-9]/i;

/**
 * Whether `text` may hold a board token or an escape: the cheap test before
 * the decoded view is built. Every token has its underscore (`_`, `\_`,
 * `%5F`, a reference, or a character that NFKC reads as one), whatever else
 * is between its characters (the daemon's
 * `may_hold_token`).
 */
const MAYBE_TOKEN = /[_%&\u0080-\u2025\u2027-\uffff]/;

/**
 * The characters a reader reads a token through (contract
 * rule 3): format characters (zero-width spaces and joiners, the soft
 * hyphen, bidi controls, tag characters, the byte order mark), the default
 * ignorables (variation selectors, Hangul fillers) and combining marks, which
 * show as nothing or only change the look of the character before them, and
 * (the #148 gate, checked in headless Chromium) U+FFFC, the object
 * replacement character (Chromium draws a box, WebKit may draw nothing: left
 * out, so a token is hidden either way), and U+2028 and U+2029, the line and
 * paragraph separators (Chromium draws nothing and breaks no line, even in
 * pre-wrap text, so any number of them is left out; a browser that breaks
 * the line there gets a line start after each, below). No ASCII character
 * is one.
 */

/** A blank the view holds back or skips (the #148 gate): any white space but a line break. */
const BLANK = /^[^\S\r\n\u2028\u2029]$/;
const IGNORED = /^[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}\ufffc\u2028\u2029]$/u;

/**
 * Where a destination starts inside a run, so destinations glued together
 * are judged one by one: an absolute scheme, or a Markdown destination
 * after `](`.
 */
const DESTINATION = /https?:\/\/|\]\(/gi;

/**
 * Absolute runs anywhere, relative ones (`/…`, `#…`, `?…`, `./…`, `../…`)
 * after a boundary, excluding letters, digits and path or fragment prefixes.
 * A fragment inside a path such as `a/#x` stays part of that path.
 */
// eslint-disable-next-line no-control-regex
const URL_RUN = /(^|[^\p{L}\p{N}./\\#])((?:[/#?]|\.\.?\/)[^\s<>"\u0000-\u001f\u007f]*)|https?:\/\/[^\s<>"\u0000-\u001f\u007f]+/giu;

/** One replacement in the text: at `start`, `removed` characters became `added`. */
export interface Edit {
  start: number;
  removed: number;
  added: number;
}

/**
 * A view of a text to look for tokens in: its characters, where each starts
 * in the text and how many characters it took there, before which of them
 * (or at the end, index `text.length`) the view left out an invisible
 * character, and (in the Markdown reading) before which of them it left out
 * a run of inline marks that holds an underscore (`under`, also in `gap`).
 */
export interface View {
  text: string;
  from: number[];
  width: number[];
  gap: Set<number>;
  under: Set<number>;
  /** Where a pending named reference stands (`PENDING`), in text order. */
  pending: number[];
  /** Where a token can start inside a construct that the view decoded (`anchoredMatches`), in text order. */
  tries: Try[];
  /** Where, in the text as written, a construct starts that the text's end leaves unfinished after the decode steps (a reader ran out of input there; the earliest), or -1. */
  unfinished: number;
}

/**
 * A place inside an escape or reference that the view decoded where a
 * reader can see a token start, because the page shows it as written there
 * (the #164 gate's Opus report, Q4, and the same rule for
 * references): `at`, a `b` right after a piece edge inside it (`x%E2%80%8`,
 * then a code span `bat_…`; `&#x`, then `ba` and `t_…`), or right after the
 * `%` of an escape's last byte (`%D6%BA`, then `t_…`, shows `%D6%bat_…`).
 * `resume` is where the construct ends in the text.
 */
export interface Try {
  at: number;
  resume: number;
}

/** A `b` or `B`: the only character a token starts with. */
const TOKEN_START_CHAR = /^b$/i;

/** A text with the raw span of each code unit: where it starts in the raw text, and how many raw characters it took. */
type Spans = Pick<View, "text" | "from" | "width">;

/**
 * Stands for an `&` that a reference decoded to until the passes end, so a
 * later pass never reads it as the start of another reference (the daemon's
 * `DECODED_AMP`). A noncharacter: one in the text itself reads as U+FFFD.
 */
const DECODED_AMP = "\ufdd0";

/** ASCII punctuation: what a Markdown backslash escapes. */
const PUNCTUATION = /^[!-/:-@[-`{-~]$/;

/** An inline Markdown mark that the Markdown reading leaves out. */
const MARK = /^[`*_~]$/;

/** The daemon's `is_ignored`: `IGNORED` without the line and paragraph separators (the view reads those as breaks too). */
const ignoredChar = (char: string): boolean => char !== "\u2028" && char !== "\u2029" && IGNORED.test(char);

/** The windows-1252 characters that numeric references 0x80 to 0x9F decode to, as HTML decodes them. */
const WINDOWS_1252 = [
  0x20ac, 0x81, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8d, 0x017d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x02dc, 0x2122,
  0x0161, 0x203a, 0x0153, 0x9d, 0x017e, 0x0178,
];

const entries = (table: string): Array<[string, string]> =>
  table.split(" ").map((entry): [string, string] => {
    const at = entry.indexOf(";");
    return [entry.slice(0, at), entry.slice(at + 1)];
  });
/**
 * The named references (`tokenEntities.ts`) are a lazy chunk, out of the
 * first load: loaded once, on the first `&` and letter
 * that is not `amp` or `AMP`. Until the chunk arrives, such a reference is
 * pending (`PENDING`): the redactor hides the text that it could join into a
 * token (`withheld`), and a redaction that met one reads `tableVersion`, so
 * a reactive view that showed hidden text redacts it again when the table
 * arrives. A failed load keeps the text hidden.
 */
let named: Map<string, string> | null = null;
let legacy: Array<[string, string]> | null = null;
let table: Promise<void> | null = null;
let tableState: "idle" | "loading" | "loaded" | "failed" = "idle";
const [tableVersion, setTableVersion] = createSignal(0);

/** How long the named references may take to arrive: after it, the load counts as failed (the exact-reading spec). */
export const TABLE_LOAD_TIMEOUT_MS = 10_000;

/**
 * Loads the named references, once. The tests and the editors' projection
 * wait on it. An error, or no table after `TABLE_LOAD_TIMEOUT_MS`, fails the
 * load: the text it would read stays hidden until a page reload loads it (a
 * table that arrives late is not used).
 */
export function loadTokenTable(): Promise<void> {
  if (table === null) {
    tableState = "loading";
    const chunk = new Promise<typeof import("./tokenEntities")>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("the token table did not load in time")), TABLE_LOAD_TIMEOUT_MS);
      import("./tokenEntities").then(
        (entities) => {
          clearTimeout(timer);
          resolve(entities);
        },
        (error: unknown) => {
          clearTimeout(timer);
          reject(error);
        },
      );
    });
    table = chunk.then(
      (entities) => {
        named = new Map(entries(entities.NAMED));
        legacy = entries(entities.LEGACY);
        tableState = "loaded";
        setTableVersion((version) => version + 1);
      },
      (error: unknown) => {
        tableState = "failed";
        throw error;
      },
    );
  }
  return table;
}

/**
 * Settles once no load of the named references is in flight, at once when
 * none is, so it fetches nothing. The editors' lazy loaders wait on it, so an
 * editor projects its text with the table (`tokenProjection.ts`). A failed
 * load settles it too; the text stays hidden.
 */
export function tokenTableSettled(): Promise<void> {
  return tableState === "loading" && table !== null ? table.catch(() => undefined) : Promise.resolve();
}

/** Where the named references are: not asked for yet, loading, loaded, or failed (the text stays hidden). */
export function tokenTableState(): "idle" | "loading" | "loaded" | "failed" {
  return tableState;
}

/** A named reference that the table, not loaded yet, would read: any value of at most `MAX_VALUE` characters, or its own text. A noncharacter: one in the text reads as U+FFFD. */
const PENDING = "\ufdd1";

/** Set by a reader that reads past the end of its pass's text: more text could still change the construct it read. */
let ranOut = false;
/** The raw start of the earliest construct that ran out since `decodedView` last reset it, or -1. */
let openAt = -1;

/**
 * The reference whose `&` comes right before `at` in `s` (the daemon's
 * `entity_at`): its value, the characters it takes from `at`, and whether it
 * is `&amp;`; or null. Numeric ones with or without `;`; named ones with `;`
 * (`NAMED`), else the longest one HTML reads without it (`LEGACY`).
 */
function referenceAt(s: string, at: number): [string, number, boolean] | null {
  if (s[at] === "#") {
    const hex = s[at + 1] === "x" || s[at + 1] === "X";
    const digit = hex ? /^[0-9a-f]$/i : /^[0-9]$/;
    const start = at + (hex ? 2 : 1);
    let end = start;
    let value = 0;
    // Past U+10FFFF it is no character: the value stops growing there.
    for (; end < s.length && digit.test(s[end] as string); end += 1) value = Math.min(value * (hex ? 16 : 10) + parseInt(s[end] as string, 16), 0x110000);
    if (end >= s.length) ranOut = true;
    if (end === start) return null;
    if (s[end] === ";") end += 1;
    if (value >= 0x80 && value <= 0x9f) value = WINDOWS_1252[value - 0x80] as number;
    // The two markers (`DECODED_AMP`, `PENDING`) never come from a decoded value.
    const char = value === 0 || value > 0x10ffff || (value >= 0xd800 && value <= 0xdfff) || value === 0xfdd0 || value === 0xfdd1 ? "\ufffd" : String.fromCodePoint(value);
    return [char, end - at, false];
  }
  let len = 0;
  while (len <= MAX_NAME && /^[A-Za-z0-9]$/.test(s[at + len] ?? "")) len += 1;
  if (at + len >= s.length) ranOut = true;
  if (len === 0) return null;
  const name = s.slice(at, at + len);
  const semicolon = s[at + len] === ";";
  if (named === null || legacy === null) {
    // Before the table: no name starts with a digit, `&amp;` and `&amp`
    // (HTML's form with no `;`) are known, and any other name is pending.
    if (/^[0-9]/.test(name)) return null;
    if ((name === "amp" || name === "AMP") && semicolon) return ["&", len + 1, true];
    if (!semicolon && (name.startsWith("amp") || name.startsWith("AMP"))) return ["&", 3, true];
    loadTokenTable().catch(() => undefined);
    return [PENDING, len + (semicolon ? 1 : 0), false];
  }
  const value = semicolon ? named.get(name) : undefined;
  if (value !== undefined) return [value, len + 1, name === "amp" || name === "AMP"];
  const found = legacy.find(([prefix]) => name.startsWith(prefix));
  return found === undefined ? null : [found[1], found[0].length, found[0] === "amp" || found[0] === "AMP"];
}

/**
 * The reference at `at` in `s`, decoded (the daemon's `decode_entities`): its
 * value with each `&` as `DECODED_AMP`, and its length. `&amp;` before more
 * reference text is decoded one level more (`&amp;lowbar;` reads as `_`).
 */
function entityAt(s: string, at: number): [string, number] | null {
  if (s[at] !== "&") return null;
  const outer = referenceAt(s, at + 1);
  if (outer === null) return null;
  const inner = outer[2] ? referenceAt(s, at + 1 + outer[1]) : null;
  const [value, taken] = inner === null ? outer : [inner[0], outer[1] + inner[1]];
  return [value.replaceAll("&", DECODED_AMP), 1 + taken];
}

/**
 * The `%XX` escape (or UTF-8 sequence of escapes) at `at` in `s`, decoded
 * (the daemon's `percent_at`): an ASCII byte or a well-formed UTF-8
 * sequence; an overlong form only of an invisible character (`ignoredChar`),
 * as a visible one stays as written.
 */
function percentAt(s: string, at: number): [string, number] | null {
  const byte = (k: number): number => {
    const p = at + 3 * k;
    if (p >= s.length || (s[p] === "%" && p + 3 > s.length)) ranOut = true;
    return s[p] === "%" && /^[0-9a-f]{2}$/i.test(s.slice(p + 1, p + 3)) ? parseInt(s.slice(p + 1, p + 3), 16) : -1;
  };
  const lead = byte(0);
  if (lead < 0) return null;
  if (lead < 0x80) return [String.fromCharCode(lead), 3];
  const count = lead >= 0xc0 && lead <= 0xdf ? 2 : lead >= 0xe0 && lead <= 0xef ? 3 : lead >= 0xf0 && lead <= 0xf7 ? 4 : 0;
  if (count === 0) return null;
  let point = lead & (0xff >> (count + 1));
  for (let k = 1; k < count; k += 1) {
    const next = byte(k);
    if (next < 0x80 || next > 0xbf) return null;
    point = (point << 6) | (next & 0x3f);
  }
  if (point > 0x10ffff || (point >= 0xd800 && point <= 0xdfff)) return null;
  const char = String.fromCodePoint(point);
  const shortest = point >= (count === 2 ? 0x80 : count === 3 ? 0x800 : 0x10000);
  if (!shortest && !ignoredChar(char)) return null;
  return [char === DECODED_AMP || char === PENDING ? "\ufffd" : char, 3 * count];
}

/**
 * One decoding pass over `src`: each construct that `step` decodes is
 * replaced by its value, every code unit of which gets the construct's raw
 * span. A piece edge inside a construct does not stop it: the view reads it
 * decoded, and `tries` reads it as written where a token can start in it.
 */
function decodePass(src: Spans, step: (s: string, at: number) => [string, number] | null): Spans {
  const s = src.text;
  let text = "";
  const from: number[] = [];
  const width: number[] = [];
  for (let i = 0; i < s.length; ) {
    if (work.on) work.steps += 1;
    ranOut = false;
    const found = step(s, i);
    if (ranOut && (openAt < 0 || (src.from[i] as number) < openAt)) openAt = src.from[i] as number;
    if (found !== null) {
      const start = src.from[i] as number;
      const last = i + found[1] - 1;
      const end = (src.from[last] as number) + (src.width[last] as number);
      text += found[0];
      for (let k = 0; k < found[0].length; k += 1) {
        from.push(start);
        width.push(end - start);
      }
      i += found[1];
      continue;
    }
    text += s[i] as string;
    from.push(src.from[i] as number);
    width.push(src.width[i] as number);
    i += 1;
  }
  return { text, from, width };
}

/** `text` as written, each code unit its own span. */
function asWritten(text: string): Spans {
  return { text, from: Array.from({ length: text.length }, (_, k) => k), width: new Array<number>(text.length).fill(1) };
}

/**
 * Steps 1 and 2 of the daemon's normalization (`normalize`), with raw spans:
 * HTML references, then `%XX` escapes, then the references that the escapes
 * revealed (`bat%26lowbar%3B…`), each pass once, so the work stays linear.
 */
function decodeAll(text: string): Spans {
  let spans = asWritten(text.replace(/[\ufdd0\ufdd1]/g, "\ufffd"));
  if (spans.text.includes("&")) spans = decodePass(spans, entityAt);
  if (spans.text.includes("%")) spans = decodePass(spans, percentAt);
  if (spans.text.includes("&")) spans = decodePass(spans, entityAt);
  spans.text = spans.text.replaceAll(DECODED_AMP, "&");
  return spans;
}

/**
 * The daemon's `push_char` over `src`, with raw spans: each character in its
 * NFKC form (an expansion, U+FB01 `fi`, gives several with one span), or a
 * gap (null, collapsed) where invisible characters (`ignoredChar`) or a piece
 * edge (`edges`, raw offsets) were; and the `tries` in each decoded
 * construct of `raw`.
 */
function symbolsOf(src: Spans, raw: string, edges: ReadonlySet<number> | null): { chars: Array<string | null>; at: number[]; span: number[]; tries: Try[] } {
  const chars: Array<string | null> = [];
  const at: number[] = [];
  const span: number[] = [];
  const tries: Try[] = [];
  const s = src.text;
  const gap = (a: number): void => {
    if (chars.length === 0 || chars[chars.length - 1] !== null) {
      chars.push(null);
      at.push(a);
      span.push(0);
    }
  };
  let lastAt = -1;
  for (let i = 0; i < s.length; ) {
    if (work.on) work.steps += 1;
    const point = s.codePointAt(i) as number;
    const len = point > 0xffff ? 2 : 1;
    const a = src.from[i] as number;
    const w = (src.from[i + len - 1] as number) + (src.width[i + len - 1] as number) - a;
    if (a !== lastAt) {
      if (edges?.has(a) === true) gap(a);
      if (w > 1 && (raw[a] === "%" || raw[a] === "&")) inside(raw, a, w, edges, tries);
    }
    lastAt = a;
    const char = s.slice(i, i + len);
    i += len;
    if (point >= 0x80 && ignoredChar(char)) {
      gap(a);
      continue;
    }
    for (const mapped of point < 0x80 ? char : char.normalize("NFKC")) {
      if (ignoredChar(mapped)) gap(a);
      else {
        chars.push(mapped);
        at.push(a);
        span.push(w);
      }
    }
  }
  return { chars, at, span, tries };
}

/**
 * The tries (`Try`) in the decoded construct of `w` characters at `a` in
 * `raw` (an escape, a reference, a reference that escapes revealed): each
 * piece edge inside it (what follows the edge can itself be a reference or
 * an escape: `x%6`, then `&#98;at_…`, which the escape pass reads as `%6b`;
 * `x&#x`, then `%62at_…`, which the revealed pass reads as `&#xba`), and in an
 * escape of two or more bytes, the place after its last byte's `%` where a
 * `b` is. The page shows the construct as written there. Each construct's
 * characters are read once.
 */
function inside(raw: string, a: number, w: number, edges: ReadonlySet<number> | null, tries: Try[]): void {
  const last = raw[a] === "%" && w > 3 ? a + w - 2 : -1;
  for (let k = a + 1; k < a + w; k += 1) {
    if (work.on) work.steps += 1;
    // At an edge, a `b`, or a reference or escape that can read as one (`&#98;`, `%62`).
    if ((edges?.has(k) === true && (raw[k] === "&" || raw[k] === "%")) || ((k === last || edges?.has(k) === true) && TOKEN_START_CHAR.test(raw[k] as string))) tries.push({ at: k, resume: a + w });
  }
}

/**
 * The view of `text` that tokens are looked for in,
 * as the daemon's matcher reads it (`board_core::secret`): HTML references
 * (numeric, and named from `tokenEntities.ts`), then `%XX` escapes (an ASCII
 * byte, a UTF-8 sequence, an overlong form of an invisible character), then
 * the references that the escapes revealed, decoded; each character in its
 * NFKC form; every ignored character (`IGNORED`) left out; blanks right
 * before a line break left out (they hang unseen in pre-wrap text); and after
 * each line break the next line's continuation syntax (any blanks and `>`
 * quote markers, with ignored characters among them) left out, so a token
 * wrapped onto a quote's next line or an indented line is whole as a reader
 * joins it (the #148 gate, F1). Where an ignored character was left out, and
 * each offset in `edges` (where a piece of rendered Markdown starts: a code
 * span, emphasis), is kept (`gap`): it ends a token as a space would
 * (`bat_…`, U+200B, then a letter), so a reader's two readings, through it
 * and at it, are both one view (PR #148 review run 1 and its gate). `always`
 * builds it whatever the text holds; `open` leaves out blanks held at the end
 * too (text that a read cut, whose next line is unknown). A reference or
 * escape that a piece edge falls inside is decoded whole, and the edge inside
 * it is no gap: its reading as written matters only where a token starts in
 * it, which `tries` records (the #164 gate, Q4). With `written`, nothing is
 * decoded (the daemon's `as_written`). With `markdown`
 * (the daemon's Markdown reading), runs of inline marks are left out too,
 * each as a gap (`under` where it holds an underscore), and a backslash
 * shows the ASCII punctuation it escapes as itself (`\_` is an underscore
 * mark, `\\` one backslash).
 */
export function decodedView(text: string, edges: ReadonlySet<number> | null = null, always = false, open = false, written = false, markdown = false): View | null {
  if (!always && !MAYBE_TOKEN.test(text)) return null;
  openAt = -1;
  const { chars, at, span, tries } = symbolsOf(written ? asWritten(text) : decodeAll(text), text, edges);
  // In the rendered text (piece edges), the Markdown reading reads a mark run
  // only where it touches a piece edge, where the parse joined text;
  // in a piece, the source pass read its marks and escapes already.
  const edgeMarks = markdown && edges !== null ? markRunsAtEdges(chars, at, span, edges) : null;
  let out = "";
  const from: number[] = [];
  const width: number[] = [];
  const gap = new Set<number>();
  const under = new Set<number>();
  const pending: number[] = [];
  let lineStart = false;
  /** Blanks held back, and the gaps and underscore runs among them: blanks dropped before a line break, else put in the view. */
  let held: Array<{ at: number; shown: string; span: number } | "gap" | "under"> = [];
  const put = (a: number, shown: string, w: number): void => {
    for (let k = 0; k < shown.length; k += 1) {
      from.push(a);
      width.push(w);
    }
    out += shown;
  };
  const left = (kind: "gap" | "under"): void => {
    gap.add(out.length);
    if (kind === "under") under.add(out.length);
  };
  const mark = (kind: "gap" | "under"): void => {
    if (held.length > 0) held.push(kind);
    else left(kind);
  };
  const flush = (): void => {
    for (const blank of held) {
      if (typeof blank === "string") left(blank);
      else put(blank.at, blank.shown, blank.span);
    }
    held = [];
  };
  /** Before a line break: the held blanks go; an underscore run among them still counts. */
  const drop = (): void => {
    if (held.includes("under")) left("under");
    held = [];
  };
  /** The next character from `k`, past a gap, or -1. */
  const next = (k: number): number => (typeof chars[k] === "string" ? k : typeof chars[k + 1] === "string" ? k + 1 : -1);
  for (let k = 0; k < chars.length; ) {
    if (work.on) work.steps += 1;
    const char = chars[k];
    if (char === null || char === undefined) {
      mark("gap");
      k += 1;
      continue;
    }
    const a = at[k] as number;
    const index = k;
    let shown = char;
    let w = span[k] as number;
    let literal = false;
    k += 1;
    // A line or paragraph separator: left out like any ignored character,
    // and, for a browser that breaks the line there, a break: blanks held
    // before it go (they would hang at the line's end; PR #164 review run 2),
    // and a line start comes after it.
    if (char === "\u2028" || char === "\u2029") {
      drop();
      gap.add(out.length);
      lineStart = true;
      continue;
    }
    // A pending reference may be any value, a line break too: blanks held
    // before it go and a line start comes after it, as at a break, so the
    // run that `withheld` hides reaches as far as a token through it could.
    if (char === PENDING) {
      drop();
      pending.push(out.length);
      put(a, PENDING, w);
      lineStart = true;
      continue;
    }
    if (markdown && edgeMarks === null && char === "\\") {
      const n = next(k);
      const escaped = n < 0 ? "" : (chars[n] as string);
      if (escaped === "_") {
        if (n > k) mark("gap");
        mark("under");
        lineStart = false;
        k = n + 1;
        continue;
      }
      if (PUNCTUATION.test(escaped)) {
        if (n > k) mark("gap");
        shown = escaped;
        w = (at[n] as number) + (span[n] as number) - a;
        literal = true;
        k = n + 1;
      }
    }
    // Judged decoded, so `>%20` or `%3E ` is continuation syntax too (PR #148 review run 1).
    if (!literal && lineStart && (shown === ">" || BLANK.test(shown))) continue;
    if (BLANK.test(shown)) {
      held.push({ at: a, shown, span: w });
      continue;
    }
    if (!literal && markdown && MARK.test(shown) && (edgeMarks === null || edgeMarks.has(index))) {
      mark(shown === "_" ? "under" : "gap");
      lineStart = false;
      continue;
    }
    if (shown === "\n" || shown === "\r") drop();
    else flush();
    put(a, shown, w);
    lineStart = shown === "\n" || (shown === "\r" && chars[next(k)] !== "\n");
  }
  if (open) held = [];
  flush();
  return { text: out, from, width, gap, under, pending, tries, unfinished: openAt };
}

/**
 * The symbols of each run of inline marks (decoded ones too, gaps among
 * them) whose span as written touches a piece edge, where the parse joined
 * text. Each symbol and each offset is read once.
 */
function markRunsAtEdges(chars: Array<string | null>, at: number[], span: number[], edges: ReadonlySet<number>): Set<number> {
  const out = new Set<number>();
  const mark = (k: number): boolean => typeof chars[k] === "string" && MARK.test(chars[k] as string);
  for (let k = 0; k < chars.length; ) {
    if (work.on) work.steps += 1;
    if (!mark(k)) {
      k += 1;
      continue;
    }
    let last = k;
    let end = k + 1;
    for (; end < chars.length && (chars[end] === null || mark(end)); end += 1) if (mark(end)) last = end;
    // The gaps right before and after the run count with it: an
    // invisible character between a piece edge and the marks leaves them
    // touching that edge on the page.
    // The range runs from the end of the character before the leading gaps
    // to the start of the one after the trailing gaps, so a gap that
    // collapsed several invisible characters still reaches an edge past its
    // first one (G2-2).
    let first = k;
    while (first > 0 && chars[first - 1] === null) first -= 1;
    const from = first > 0 ? (at[first - 1] as number) + (span[first - 1] as number) : 0;
    const to = end < chars.length ? (at[end] as number) : (at[end - 1] as number) + (span[end - 1] as number);
    let touches = false;
    for (let e = from; e <= to && !touches; e += 1) touches = edges.has(e);
    if (touches) for (let j = k; j <= last; j += 1) out.add(j);
    k = end;
  }
  return out;
}

/**
 * Each token in `view`: a `BOARD_TOKEN` match (in the Markdown reading, a
 * `MARKDOWN_TOKEN` match with an underscore run left out in group 2's span)
 * with no letter or digit right before or after it in the view, unless an
 * ignored character was left out between them (before it, also one that the
 * raw text shows). Every match, accepted or not,
 * is followed by a try one character on, so a token that overlaps an
 * accepted one (a piece edge can make a run's last base32 character, a `b`,
 * the end of one token and the start of the next) is found too (the #164
 * gate). The work stays linear: a try that starts inside a token's payload
 * fails at once (no `_` follows three base32 characters there; in the
 * Markdown reading, at most 56 characters on), and each start is tried once.
 */
function* tokenMatches(view: View, markdown: boolean, raw: string): Generator<RegExpExecArray> {
  if (markdown && view.under.size === 0) return;
  const text = view.text;
  /**
   * Whether the raw character right before raw offset `at` is a letter or
   * digit in its NFKC form. One that NFKC expands into several characters
   * (U+2105 reads as `c/o`) is not: without NFKC, the token stands alone.
   */
  const rawWordBefore = (at: number): boolean => {
    const low = raw.charCodeAt(at - 1);
    const char = raw.slice(at - (low >= 0xdc00 && low <= 0xdfff && at >= 2 ? 2 : 1), at);
    const mapped = [...char.normalize("NFKC")];
    return mapped.length === 1 && WORD_CHAR.test(mapped[0] as string);
  };
  const pattern = markdown ? MARKDOWN_TOKEN : BOARD_TOKEN;
  pattern.lastIndex = 0;
  for (let m = pattern.exec(text); m !== null; m = pattern.exec(text)) {
    if (work.on) work.steps += 1;
    const start = m.index;
    const end = start + m[0].length;
    // A letter or digit before the token touches it only where a reader of
    // the raw text sees it touch too: decoding can put one there
    // (`&incare;bat%5F…` decodes to `c/obat_…`; #173 review run 2).
    const before = start === 0 || view.gap.has(start) || !WORD_CHAR.test(text[start - 1] as string) || !rawWordBefore(view.from[start] as number);
    const after = endsAt(view, raw, end);
    // The underscore run: right after `bat`, before or after a hard break
    // (group 1 can take the break's backslash), or after the line break in group 2.
    const body = start + (m[1] ?? "").length;
    let underscore = !markdown;
    for (let k = start + m[0].search(/t/i) + 1; !underscore && k <= body + (m[2] ?? "").length; k += 1) underscore = view.under.has(k);
    if (before && after && underscore) yield m;
    pattern.lastIndex = start + 1;
  }
}

/**
 * Whether a token can end before view character `end`: at the view's end, a
 * gap, a character that is no letter or digit, or one that came from an
 * escape or reference: the page shows its `%` or `&` as written right after
 * the token (the #164 gate, Q4 and N1), or a character that NFKC changes.
 */
function endsAt(view: View, raw: string, end: number): boolean {
  if (end === view.text.length || view.gap.has(end) || !WORD_CHAR.test(view.text[end] as string)) return true;
  const at = view.from[end] as number;
  const width = view.width[end] as number;
  // One that the token ends inside (a ligature's second letter, `&fjlig;`
  // read as `fj`) still touches it, also when it came from a reference:
  // the span is checked first.
  if (at === view.from[end - 1]) return false;
  if (width > 1 && (raw[at] === "%" || raw[at] === "&")) return true;
  // A character that NFKC changes, right after the token (U+2105 reads as
  // `c/o`, a fullwidth digit as its ASCII digit): without NFKC, the token
  // stands alone.
  const source = raw.slice(at, at + width);
  return source.normalize("NFKC") !== source;
}

/** Where the construct (an escape or a reference) or the character at `at` in `text` ends, as written: its syntax only, read once. */
function constructEnd(text: string, at: number): number {
  if (text[at] === "%") return /^[0-9a-f]{2}$/i.test(text.slice(at + 1, at + 3)) ? at + 3 : at + 1;
  if (text[at] !== "&") return at + 1;
  let k = at + 1;
  if (text[k] === "#") {
    k += 1;
    const hex = text[k] === "x" || text[k] === "X";
    if (hex) k += 1;
    while (k < text.length && (hex ? /[0-9a-f]/i : /[0-9]/).test(text[k] as string)) k += 1;
  } else while (k < text.length && k - at <= MAX_NAME && /[a-z0-9]/i.test(text[k] as string)) k += 1;
  return text[k] === ";" ? k + 1 : k;
}

/** `BOARD_TOKEN` and `MARKDOWN_TOKEN`, matched only where the search starts. */
const TOKEN_HERE = new RegExp(BOARD_TOKEN.source, "iy");
const MARKDOWN_HERE = new RegExp(MARKDOWN_TOKEN.source, "iy");

/**
 * The most view characters a token takes: `bat_`, an escaped underscore's
 * `\`, 52 base32 characters, and a `\` and CRLF break after each of the 55
 * characters that `BREAK` may follow.
 */
const TOKEN_VIEW_MAX = 4 + 1 + 52 + 55 * 3;

/** The start of a token, whole (`b`, `ba`, `bat`, then the underscore and body characters, a break between two, and a break or a hard break's `\` at the end). */
const TOKEN_PREFIX = new RegExp(String.raw`^b(?:${BREAK}a(?:${BREAK}t(?:${BREAK}\\?(?:_(?:${BREAK}[a-z2-7]){0,52})?)?)?)?(?:\\|\\?(?:\r\n|\r|\n))?$`, "i");
/** What a construct cut at a window's end can show as written: at most its name, its `&`, `#` or `%` and a few more. */
const CUT_TAIL = MAX_NAME + 6;

/**
 * Each token that starts at one of `view.tries` (the #164 gate, Q4), as the
 * payload's range in `text`: the construct's characters from `at` to
 * `resume`, read fresh (as written, with any reference among them decoded),
 * then the view from `resume` on. A token is found from
 * there if it stands alone at its end (`endsAt`); at its start it does, as a
 * piece edge or a shown `%` is before it. `%`, `&` and `;` are in no token,
 * so a construct can be read as written only at a token's two ends: here at
 * its start, in `endsAt` at its end, and decoded everywhere between, which
 * the view does. So one view and these tries find every token of every
 * reading. A construct read as written holds no `_`, so a token never ends
 * inside it; one longer than `TOKEN_VIEW_MAX` from `at` (a long numeric
 * reference) starts none. Each try reads at most `TOKEN_VIEW_MAX` characters
 * of each, and the view's index moves forward only, so the work stays linear.
 */
function* anchoredMatches(text: string, view: View, markdown: boolean): Generator<{ start: number; end: number }> {
  const pattern = markdown ? MARKDOWN_HERE : TOKEN_HERE;
  let j = 0;
  for (const t of view.tries) {
    if (work.on) work.steps += 1;
    while (j < view.from.length && (view.from[j] as number) < t.resume) {
      if (work.on) work.steps += 1;
      j += 1;
    }
    // The rest of the construct, read fresh and decoded (G1), in the same
    // reading. Its syntax holds no `_` or `\`, so a token takes at most `bat`
    // from it: 64 characters as written decide, unless one long construct
    // (a numeric reference with leading zeros) fills them; then the rest is
    // read whole, once.
    // The window reaches at least the end of the first construct at `at`,
    // so its first character is the fresh part's first character: a try
    // whose first character can start no token stops there, before any more
    // of a long construct is decoded. Each try reads its own first
    // construct once.
    const cut = Math.min(t.resume, Math.max(t.at + 64, constructEnd(text, t.at)));
    let piece = decodedView(text.slice(t.at, cut), null, true, false, false, markdown) as View;
    if (!TOKEN_START_CHAR.test(piece.text[0] ?? "")) continue;
    if (cut < t.resume) {
      if (piece.text.length > 3) continue;
      // The rest of a long construct, read in a window that doubles until it
      // reaches the construct's end. A token goes on past the fresh part, so
      // the fresh part must be the start of a token (`TOKEN_PREFIX`). Only one
      // construct can cross a window's end (as written: at most its name and
      // a few marks, `CUT_TAIL` characters), so once the rest of the window
      // is no token's start, no wider window is: the try stops there, each
      // try reads a bounded part, and the work stays linear (G2-6).
      let reach = cut;
      const starts = (): boolean => TOKEN_PREFIX.test(piece.text.slice(0, Math.max(1, piece.text.length - CUT_TAIL)));
      while (reach < t.resume && starts()) {
        if (work.on) work.steps += 1;
        reach = Math.min(t.resume, t.at + 2 * (reach - t.at));
        piece = decodedView(text.slice(t.at, reach), null, true, false, false, markdown) as View;
      }
      if (reach < t.resume) continue;
    }
    const fresh = piece.text;
    if (!TOKEN_START_CHAR.test(fresh[0] ?? "")) continue;
    pattern.lastIndex = 0;
    const m = pattern.exec(fresh + view.text.slice(j, j + TOKEN_VIEW_MAX));
    if (m === null || m[0].length <= fresh.length) continue;
    const prefix = (m[1] ?? "").length;
    if (markdown) {
      // The underscore run, in the fresh part or in the view after it.
      const under = (k: number): boolean => (k <= fresh.length && piece.under.has(k)) || (k >= fresh.length && view.under.has(j + k - fresh.length));
      let found = false;
      for (let k = m[0].search(/t/i) + 1; !found && k <= prefix + (m[2] ?? "").length; k += 1) found = under(k);
      if (!found) continue;
    }
    const end = j + m[0].length - fresh.length;
    if (!endsAt(view, text, end)) continue;
    const first = prefix + (m[2] ?? "").length;
    const start = first < fresh.length ? t.at + (piece.from[first] as number) : (view.from[j + first - fresh.length] as number);
    yield { start, end: (view.from[end - 1] as number) + (view.width[end - 1] as number) };
  }
}

/**
 * A view character that a token can run through next to a pending reference:
 * base32, the prefix's `_` and `\`, a line break, a pending reference, and
 * what the later passes can join with a reference's value: any
 * letter or digit (hex digits and names), `#`, `;`, `%` and `&`; and the
 * inline marks `*`, `` ` `` and `~`, which the Markdown reading can leave out.
 */
const JOINS = /^[a-z0-9_\\\r\n#;%&*`~\ufdd1]$/i;
/** What a line break that a pending reference ends can hold after it (`%0A`, `&#x0A;`), and before it after its `&` or `%` (`withheld`). */
const AFTER_PENDING = /^[0-9a-fx#;]$/i;
const BEFORE_PENDING = /^[a-z0-9#;]$/i;
const BASE32 = /^[a-z2-7]$/i;

/**
 * The edits that hide what pending references (`PENDING`) could join into a
 * token: for each, the run of view characters around it that a token can run
 * through (`JOINS`), hidden when its base32 characters, plus `MAX_VALUE` and
 * the reference's own length for each pending reference in it (a reference
 * read without `;` leaves the rest of its name as letters), reach the 52 a
 * token needs. Short text stays readable (`Tom &copy; 2026`). Each run is
 * scanned once, so the work stays linear.
 */
function withheld(view: View, raw: string): Edit[] {
  const out: Edit[] = [];
  const text = view.text;
  /**
   * A view character that came from a construct (its raw text starts with
   * `&` or `%`): with the table pending or failed, the reading cannot finish
   * the constructs around a pending reference, so such a character (a
   * numeric reference's control character, say) never ends the run, and it
   * counts as an unresolved value (G2-1).
   */
  const decoded = (k: number): boolean => (view.width[k] as number) > 1 && (raw[view.from[k] as number] === "&" || raw[view.from[k] as number] === "%");
  const joins = (k: number): boolean => JOINS.test(text[k] as string) || decoded(k);
  // A pending reference, with the construct around it, can decode to a line
  // break, so blanks and `>` right next to that construct can be held blanks
  // or continuation syntax, not a stop: after it, past hex digits,
  // `x`, `#` and `;` (`%0A`, `&#10;`); before it, past an `&` or `%` that
  // starts it and its name or number.
  const spacer = (char: string | undefined): boolean => char === ">" || (char !== undefined && BLANK.test(char));
  const breakEndsAt = (k: number): boolean => {
    let i = k;
    while (i >= 0 && text[i] !== PENDING && AFTER_PENDING.test(text[i] as string)) i -= 1;
    return text[i] === PENDING;
  };
  const breakStartsAt = (k: number): boolean => {
    if (text[k] !== PENDING && text[k] !== "&" && text[k] !== "%") return false;
    let i = text[k] === PENDING ? k : k + 1;
    while (i < text.length && text[i] !== PENDING && BEFORE_PENDING.test(text[i] as string)) i += 1;
    return text[i] === PENDING;
  };
  let done = -1;
  for (const p of view.pending) {
    if (p <= done) continue;
    let first = p;
    for (;;) {
      if (first > 0 && joins(first - 1)) first -= 1;
      else if (spacer(text[first - 1]) && breakStartsAt(first)) while (spacer(text[first - 1])) first -= 1;
      else break;
    }
    let last = p;
    for (;;) {
      if (last + 1 < text.length && joins(last + 1)) last += 1;
      else if (spacer(text[last + 1]) && breakEndsAt(last)) while (spacer(text[last + 1])) last += 1;
      else break;
    }
    done = last;
    let count = 0;
    for (let k = first; k <= last; k += 1) {
      if (work.on) work.steps += 1;
      const char = text[k] as string;
      count += char === PENDING ? MAX_VALUE + (view.width[k] as number) : BASE32.test(char) ? 1 : decoded(k) ? MAX_VALUE : 0;
    }
    if (count >= 52) {
      const start = view.from[first] as number;
      out.push({ start, removed: (view.from[last] as number) + (view.width[last] as number) - start, added: 1 });
    }
  }
  return out;
}

/** Whether `redactEdits` may find anything in `text` (a cheap test, so text with nothing to redact skips the scan). */
export function mayRedact(text: string): boolean {
  return text.includes("=") || MAYBE_TOKEN.test(text);
}

/** The edits that redact `text`: each token value in each access link, and each board-format token, as its own range (with `markdown`, also in the Markdown reading). */
export function redactEdits(text: string, edges: ReadonlySet<number> | null = null, markdown = false, links = true): Edit[] {
  const edits: Edit[] = [];
  const values = (piece: string, at: number): void => {
    for (const range of tokenRanges(piece)) {
      if (range.end > range.start && piece.slice(range.start, range.end) !== "…") edits.push({ start: at + range.start, removed: range.end - range.start, added: 1 });
    }
  };
  if (links && text.includes("=")) {
    URL_RUN.lastIndex = 0;
    for (let m = URL_RUN.exec(text); m !== null; m = URL_RUN.exec(text)) {
      if (work.on) work.steps += 1;
      const run = m[2] ?? m[0];
      const runAt = m.index + (m[2] === undefined ? 0 : (m[1] ?? "").length);
      // Each destination in the run on its own: a link to another site glued
      // to an access link keeps every parameter, and a relative destination
      // after `](` is judged as one (PR #90 review runs 3 and 4). A daemon
      // access URL inside another site's URL (in its query, say) is redacted
      // too, which changes that link: a credential is never shown or sent.
      const starts = [0];
      DESTINATION.lastIndex = 1;
      for (let s = DESTINATION.exec(run); s !== null; s = DESTINATION.exec(run)) {
        if (work.on) work.steps += 1;
        const at = s[0] === "](" ? s.index + 2 : s.index;
        if (at > 0 && at > (starts[starts.length - 1] as number)) starts.push(at);
      }
      starts.forEach((from, i) => {
        const piece = run.slice(from, starts[i + 1] ?? run.length);
        if (accessLink(piece)) values(piece, runAt + from);
      });
    }
  }
  // A board-format token anywhere, also percent-encoded (`%3Dbat_…`,
  // `ba%74%5F…`), wrapped across lines (P2-7), onto a quote's next line or
  // with invisible characters inside: found in the decoded
  // view, redacted in the raw text, the `bat_` prefix kept (the line breaks,
  // continuation syntax and invisible characters inside the value go with it).
  // One decoded view, and a try from each place inside an escape or a
  // reference where a token can start (the #164 gate's Opus report, Q4): a
  // piece that ends inside one (`x%E2%80%8`) can show the next piece's
  // `bat_…` as a token, with a later split escape (`ba%7`, then `4_…`)
  // decoded. The tokens of the view and of the tries all go.
  // The decoded text, and the text as written (no reference or escape
  // decoded): decoding can put a letter next to a token that a reader of the
  // raw text sees whole (`&incare;bat_…` decodes to `c/obat_…`; the daemon's
  // `as_written`). With `markdown` (a Markdown source or its
  // rendered text), each again in the Markdown reading (marks left out).
  const views: Array<[View | null, boolean]> = [];
  const written = text.includes("&") || text.includes("%");
  for (const md of markdown ? [false, true] : [false]) {
    views.push([decodedView(text, edges, false, false, false, md), md]);
    if (written) views.push([decodedView(text, edges, false, false, true, md), md]);
  }
  for (const [decoded, md] of views) {
    if (decoded === null) continue;
    for (const m of tokenMatches(decoded, md, text)) {
      const first = m.index + (m[1] ?? "").length + (m[2] ?? "").length;
      const last = m.index + m[0].length - 1;
      const start = decoded.from[first] as number;
      const end = (decoded.from[last] as number) + (decoded.width[last] as number);
      edits.push({ start, removed: end - start, added: 1 });
    }
    for (const found of anchoredMatches(text, decoded, md)) edits.push({ start: found.start, removed: found.end - found.start, added: 1 });
    if (decoded.pending.length > 0) {
      // Read again when the table arrives (`loadTokenTable`).
      tableVersion();
      edits.push(...withheld(decoded, text));
    }
  }
  // The link values and each view's tokens, tries and withheld runs come
  // as a few lists, each in text order: they are merged run by run, never
  // sorted (gate G7), overlapping ranges joined into one (a board token that
  // is also a link's value is one edit), so applying them never moves back.
  const runs: Edit[][] = [];
  for (const e of edits) {
    const run = runs[runs.length - 1];
    const last = run?.[run.length - 1];
    if (run === undefined || (last !== undefined && e.start < last.start)) runs.push([e]);
    else run.push(e);
  }
  return joinOverlaps(mergeRuns(runs));
}

/** Ordered runs of edits merged into one ordered list, two runs at a time: linear for the few runs `redactEdits` makes. */
function mergeRuns(runs: Edit[][]): Edit[] {
  let list = runs.filter((run) => run.length > 0);
  while (list.length > 1) {
    const next: Edit[][] = [];
    for (let r = 0; r < list.length; r += 2) {
      const a = list[r] as Edit[];
      const b = list[r + 1];
      if (b === undefined) {
        next.push(a);
        continue;
      }
      const out: Edit[] = [];
      let i = 0;
      let j = 0;
      while (i < a.length || j < b.length) {
        if (work.on) work.steps += 1;
        out.push((j >= b.length || (i < a.length && (a[i] as Edit).start <= (b[j] as Edit).start) ? a[i++] : b[j++]) as Edit);
      }
      next.push(out);
    }
    list = next;
  }
  return list[0] ?? [];
}

/** Ordered edits with each overlap joined into one edit. */
function joinOverlaps(edits: readonly Edit[]): Edit[] {
  const merged: Edit[] = [];
  for (const e of edits) {
    const last = merged[merged.length - 1];
    if (last !== undefined && e.start < last.start + last.removed) {
      last.removed = Math.max(last.start + last.removed, e.start + e.removed) - last.start;
    } else merged.push({ ...e });
  }
  return merged;
}

/** `text` with `edits` applied (each range replaced by `…`). */
function applyEdits(text: string, edits: readonly Edit[]): string {
  let out = "";
  let last = 0;
  for (const e of edits) {
    // The consumed-source cursor never moves back (edits are merged; this
    // keeps a stray overlap from restoring text an earlier edit removed).
    if (e.start + e.removed <= last) continue;
    out += `${text.slice(last, Math.max(last, e.start))}…`;
    last = e.start + e.removed;
  }
  return out + text.slice(last);
}

/** A link target as text: every token value of an access link to this daemon, and any board-format token, replaced by `…`. */
export function shownTarget(raw: string): string {
  const target = raw.trim();
  return applyEdits(target, redactEdits(target));
}

/**
 * `text` with every access link in it redacted, for text the renderer shows:
 * a source the parser keeps as text (a link whose destination names an IPv6
 * host, `[::1]`, say) shows no token either; and a token in `board`'s own
 * format is redacted wherever it stands. The Markdown parser redacts its
 * whole source first (`parseMarkdown`), so no markup can split a token out of
 * reach, and code is redacted too: a token in a code block is as much a
 * credential as one in prose.
 */
export function redactText(text: string): string {
  return mayRedact(text) ? applyEdits(text, redactEdits(text)) : text;
}

/**
 * `redactText`, with a map from offsets in `text` to offsets in the result,
 * so spans computed on the source as written (mentions) still point at the
 * same characters: only the redacted values move or shrink, and an offset
 * inside one maps to its start.
 */
export function redactTracked(text: string, markdown = false): { text: string; at: (offset: number) => number } {
  const edits = redactEdits(text, null, markdown);
  const shift: number[] = [];
  let total = 0;
  for (const e of edits) {
    shift.push(total);
    total += e.added - e.removed;
  }
  // How many edits start before the last offset asked: callers ask in text
  // order (mention starts and ends), so the pointer only moves forward (gate
  // G7); an offset before the last one starts it again.
  let lo = 0;
  return {
    text: applyEdits(text, edits),
    at: (offset) => {
      // `shift[k]` is the length change of the edits before k.
      if (lo > 0 && (edits[lo - 1] as Edit).start >= offset) lo = 0;
      while (lo < edits.length && (edits[lo] as Edit).start < offset) {
        if (work.on) work.steps += 1;
        lo += 1;
      }
      if (lo === 0) return offset;
      const k = lo - 1;
      const e = edits[k] as Edit;
      const before = shift[k] as number;
      return offset < e.start + e.removed ? e.start + before : offset + before + e.added - e.removed;
    },
  };
}

/**
 * `parts` as one text, redacted: each part's start is a piece edge, and
 * each part keeps its place (an edit keeps its `…` in the part where it
 * starts). A title and the mention labels the page puts in it are scanned
 * joined, so no token forms across a label (gate G2).
 */
export function redactParts(parts: readonly string[]): string[] {
  const joined = parts.join("");
  if (!mayRedact(joined)) return [...parts];
  const edges = new Set<number>();
  let at = 0;
  for (const part of parts) {
    if (at > 0) edges.add(at);
    at += part.length;
  }
  const edits = redactEdits(joined, edges);
  const out: string[] = [];
  let k = 0;
  let from = 0;
  for (const part of parts) {
    const to = from + part.length;
    while (k < edits.length && (edits[k] as Edit).start + (edits[k] as Edit).removed <= from) k += 1;
    let cursor = from;
    let shown = "";
    for (let j = k; j < edits.length && (edits[j] as Edit).start < to; j += 1) {
      const e = edits[j] as Edit;
      shown += part.slice(cursor - from, Math.max(e.start, from) - from) + (e.start >= from ? "\u2026" : "");
      cursor = Math.min(e.start + e.removed, to);
    }
    out.push(shown + part.slice(Math.max(cursor, from) - from));
    from = to;
  }
  return out;
}
