// Test-only (the token gate G1 to G5): builds each gate
// input at run time from neutral steps (a seeded body, the prefix, an
// encoding step per character, an invisible gap, a mention label), so no
// input is a literal in the source. Tests and the e2e helpers import it;
// no app module does (`scripts/build-ui.sh` leaves it out of `dist/`).
import { NAMED } from "./tokenEntities";

const B32 = "abcdefghijklmnopqrstuvwxyz234567";

/** A token body of `length` base32 characters from `seed` (mulberry32), never a fixed string. */
export function seededBody(seed: number, length = 52): string {
  let state = seed | 0;
  let out = "";
  for (let k = 0; k < length; k += 1) {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    out += B32[((t ^ (t >>> 14)) >>> 0) % 32];
  }
  return out;
}

/** The token prefix, built from its letters. */
export const PREFIX = ["b", "a", "t", "_"].join("");
/** One invisible character (U+200B), made at run time. */
export const GAP = String.fromCodePoint(0x200b);

/** `c` as a percent escape. */
const escape = (c: string): string => `%${(c.codePointAt(0) as number).toString(16).toUpperCase().padStart(2, "0")}`;
/** The name of a named reference whose value is `c`, from the generated table. */
const nameFor = (c: string): string => {
  const entry = NAMED.split(" ").find((e) => e.slice(e.indexOf(";") + 1) === c && /^[a-z]{4,}$/.test(e.slice(0, e.indexOf(";"))));
  if (entry === undefined) throw new Error("testForms: no named reference");
  return entry.slice(0, entry.indexOf(";"));
};
/** The prefix's letters before the underscore. */
const STEM = PREFIX.slice(0, 3);
const UNDERSCORE = PREFIX.slice(3);

export type GateId = "G1a" | "G1b" | "G1c" | "G1-href" | "G3" | "G4";

/** A gate input with `body` as its token body. */
export function gateForm(id: GateId, body: string): string {
  switch (id) {
    case "G1a": {
      // The underscore as a numeric reference whose last digit is an escape.
      const code = String(UNDERSCORE.codePointAt(0));
      return `${STEM}&#${code.slice(0, -1)}${escape(code.slice(-1))};${body}`;
    }
    case "G1b": {
      // The underscore as a named reference with one letter of its name escaped.
      const name = nameFor(UNDERSCORE);
      return `${STEM}&${name.slice(0, 3)}${escape(name.charAt(3))}${name.slice(4)};${body}`;
    }
    case "G1c": {
      // The second letter as an escape with an invisible character inside it.
      const hex = escape(STEM.charAt(1)).slice(1);
      return `${STEM.charAt(0)}%${hex.charAt(0)}${GAP}${hex.charAt(1)}${STEM.charAt(2)}${UNDERSCORE}${body}`;
    }
    case "G1-href":
      return `[x](https://example.invalid/${gateForm("G1b", body)})`;
    case "G3":
    case "G4":
      return `${PREFIX}${body}`;
  }
}

/** G2: an item title whose mention label completes the token, and the display name that the mentioned agent gets. */
export function gateTitle(body: string, handle: string): { title: string; displayName: string } {
  return { title: `${PREFIX}${body.slice(0, 26)}${GAP}@${handle}`, displayName: body.slice(26) };
}

/** The prefix and the first half of `body`, each character an escape. */
const escapedHead = (body: string): string => Array.from(PREFIX + body.slice(0, 26), escape).join("");

/** G5: a text that a capped preview cuts inside an encoded token, among invisible characters. */
export function gatePreview(body: string, cap: number): string {
  return `${"x".repeat(cap - 2000)} ${escapedHead(body)}${GAP.repeat(2000)}${body.slice(26)}`;
}

/** The `gap`, `mark` and `linebreak` steps' kinds (the vector file's `builder` note), made at run time. */
const VECTOR_GAPS: Record<string, string> = {
  zwsp: String.fromCodePoint(0x200b),
  zwj: String.fromCodePoint(0x200d),
  "soft-hyphen": String.fromCodePoint(0xad),
  "word-joiner": String.fromCodePoint(0x2060),
  bom: String.fromCodePoint(0xfeff),
  object: String.fromCodePoint(0xfffc),
  "line-separator": String.fromCodePoint(0x2028),
  "paragraph-separator": String.fromCodePoint(0x2029),
};
const VECTOR_MARKS: Record<string, string> = { star: "*", underscore: "_", backtick: "`", tilde: "~", backslash: "\\" };
const VECTOR_BREAKS: Record<string, string> = { lf: "\n", crlf: "\r\n", cr: "\r", hard: "\\\n", quote: "\n> ", indent: "\n   ", "blank-before": " \n" };

/** The token gate's second round (G2-1 to G2-8), built from neutral steps. */
export type Gate2Id = "G2-1" | "G2-2" | "G2-3" | "G2-5" | "G2-7" | "G2-8";

/** A gate-2 input with `body` as its token body (its length is the caller's). */
export function gate2Form(id: Gate2Id, body: string): string {
  switch (id) {
    case "G2-3":
      // A token as a plain path segment, which the server serves the app on.
      return `/${PREFIX}${body}`;
    case "G2-1":
      // Two body halves around an escaped hex-reference start and a named reference whose value finishes it.
      return `${PREFIX}${body.slice(0, 25)}${escape("&")}${escape("#")}x6&${["fj", "lig"].join("")};${body.slice(25, 50)}`;
    case "G2-5":
      // The two halves in two paragraphs: a blank line, a named limit in the source.
      return `${PREFIX}${body.slice(0, 26)}\n\n${body.slice(26)}`;
    case "G2-2":
      // The prefix, an escaped mark and two invisible characters, then a link whose label is the body.
      return `${PREFIX}${escape("*")}${GAP}${GAP}[${body}](https://example.invalid/)`;
    case "G2-7":
      // A backslash escape before the underscore, the backslash itself an escape.
      return `${STEM}${escape("\\")}${UNDERSCORE}${body}`;
    case "G2-8":
      // A body over 52 characters: a named limit, which stays visible.
      return `Resolved ${PREFIX}${body} done`;
  }
}

/** G2-4: a text that a capped read cuts inside the leading zeros of a reference to an invisible character, inside a token. */
export function gate2Preview(body: string, cap: number): string {
  return `${"x".repeat(cap - 2000)} ${PREFIX}${body.slice(0, 26)}&#${"0".repeat(3000)}${String((GAP.codePointAt(0) as number))};${body.slice(26)}`;
}

/** One step of a shared token vector (crates/board-core/tests/vectors/token-shape.json, its `builder` note). */
export type VectorStep = readonly unknown[];

/** The byte-order smallest name for each value, among the table's names with `;`. */
let namesByValue: Map<string, string> | null = null;
const nameOf = (c: string): string | undefined => {
  if (namesByValue === null) {
    namesByValue = new Map();
    for (const entry of NAMED.split(" ")) {
      const name = entry.slice(0, entry.indexOf(";"));
      const value = entry.slice(entry.indexOf(";") + 1);
      const held = namesByValue.get(value);
      // Names are ASCII, so code-unit order is byte order.
      if (held === undefined || name < held) namesByValue.set(value, name);
    }
  }
  return namesByValue.get(c);
};

/**
 * Builds a vector case's text from its steps, exactly as the vector file's
 * `builder` note says (the daemon's test builds the same bytes). An unknown
 * step, mode, form, option or order throws, naming the case.
 */
export function buildVector(steps: readonly VectorStep[], name: string): string {
  const fail = (what: string): never => {
    throw new Error(`token vectors: ${name}: ${what}`);
  };
  const hex = (n: number, lower: boolean): string => (lower ? n.toString(16) : n.toString(16).toUpperCase());
  const encodeAll = (piece: string, form: unknown, options: Record<string, unknown> = {}): string => {
    for (const key of Object.keys(options)) if (!["semicolon", "zeros", "hexcase"].includes(key)) fail(`unknown option ${key}`);
    const semicolon = options["semicolon"] === false ? "" : ";";
    const zeros = "0".repeat(Number(options["zeros"] ?? 0));
    const lower = options["hexcase"] === "lower";
    return Array.from(piece, (c) => {
      const point = c.codePointAt(0) as number;
      if (form === "percent") return Array.from(new TextEncoder().encode(c), (b) => `%${hex(b, lower).padStart(2, "0")}`).join("");
      if (form === "numeric") return `&#${zeros}${point}${semicolon}`;
      if (form === "hex") return `&#x${zeros}${hex(point, lower)}${semicolon}`;
      if (form === "named") return `&${nameOf(c) ?? fail("no named reference")}${semicolon}`;
      return fail(`unknown form ${String(form)}`);
    }).join("");
  };
  const pieces: string[] = [];
  const last = (): string => (pieces.length > 0 ? (pieces[pieces.length - 1] as string) : fail("no piece to change"));
  const swap = (piece: string): void => {
    pieces[pieces.length - 1] = piece;
  };
  for (const step of steps) {
    const [kind, a, b] = step;
    if (kind === "text") pieces.push(String(a));
    else if (kind === "prefix") pieces.push(PREFIX);
    else if (kind === "gap" || kind === "mark" || kind === "linebreak") {
      const table = kind === "gap" ? VECTOR_GAPS : kind === "mark" ? VECTOR_MARKS : VECTOR_BREAKS;
      pieces.push(table[String(a)] ?? fail(`unknown ${kind} kind ${String(a)}`));
    }
    else if (kind === "body") pieces.push(Array.from({ length: Number(a) }, (_, i) => B32[(i * 7 + Number(b)) % 32]).join(""));
    else if (kind === "case") {
      const ascii = (c: string): boolean => (c.codePointAt(0) as number) < 0x80;
      if (a === "upper") swap(Array.from(last(), (c) => (ascii(c) ? c.toUpperCase() : c)).join(""));
      else if (a === "lower") swap(Array.from(last(), (c) => (ascii(c) ? c.toLowerCase() : c)).join(""));
      else if (a === "mixed") swap(Array.from(last(), (c, i) => (ascii(c) ? (i % 2 === 0 ? c.toUpperCase() : c.toLowerCase()) : c)).join(""));
      else fail(`unknown case mode ${String(a)}`);
    } else if (kind === "encode") swap(encodeAll(last(), a, (b ?? {}) as Record<string, unknown>));
    else if (kind === "layer") {
      const piece = last();
      if (a === "escapes") swap(encodeAll(piece, "percent"));
      else if (a === "references") swap(encodeAll(piece, "numeric"));
      else if (a === "escapes-then-references") swap(encodeAll(piece, "numeric").replaceAll("&", "%26"));
      else if (a === "references-then-escapes") swap(encodeAll(piece, "percent").replaceAll("%", "&#37;"));
      else if (a === "references-escapes-references") swap(encodeAll(piece, "numeric").replaceAll("&", "%26").replaceAll("%", "&#37;"));
      else fail(`unknown layer order ${String(a)}`);
    } else if (kind === "deeper") swap(last().replaceAll("&", "&amp;"));
    else fail(`unknown step ${String(kind)}`);
  }
  return pieces.join("");
}
