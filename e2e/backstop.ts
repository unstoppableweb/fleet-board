// The token backstop: a test-time check, never shipped in
// the UI bundle. Every page of a test's browser context flags (never
// rewrites) a sign-in token in `board`'s own format in a text node, any
// attribute, the value of a form control the UI fills (checked when the
// control is added, and on every script write of its `value`), and what a
// script writes to the clipboard (`navigator.clipboard.writeText`, a copy
// event's `setData`). Attribute writes are checked at once; the rest in a
// MutationObserver, which also checks all text joined in page order before
// a later task can change it (a token split across elements, PR #106 gate).
//
// The detector is independent of the redactor (gate G6):
// simpler and stricter, it needs no entity table. After NFKC and one line
// break joined (with its blanks and `>` markers), it flags any reading in
// which `bat_` and 52 base32 characters stand together: each `%` or `&`
// construct may stand for 0 to 3 of them or show as written, and invisible
// characters and Markdown marks may stand between them; no edges. Text inside an editable region is the viewer's
// own typing and is not checked. Each hit reports only where it was, never
// the value, and the test fails after it runs if there was any. Specs
// import `test` and `expect` from here instead of `@playwright/test`.
import { test as base, expect, type BrowserContext, type Page } from "@playwright/test";

export { expect };

/** The page-side observer: plain JavaScript with no imports, run before the page's own scripts (`installBackstop`). */
function observe(): void {
  const report = (window as unknown as { __boardTokenBackstop?: (where: string) => void }).__boardTokenBackstop;
  const INVISIBLE = /^[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}\ufffc\u2028\u2029]$/u;
  /**
   * One line break (a hard break's `\` too) with the blanks and `>` markers
   * after it, never a blank line; and U+2028 or U+2029, which Chromium draws
   * as nothing, with the same after it. Each becomes BREAK, which the walk
   * skips, joining the blanks that hang before it. Both start at the break,
   * never at a blank, so a long run of blanks is read once.
   */
  // What can stand after a break as the next line's continuation, as the
  // redactor reads it: blanks and `>` markers, raw or as escapes (`%20`,
  // `%09`, `%3E`), and invisible characters among them, raw or as escapes.
  // The pattern also takes any escaped UTF-8 character; `joined` then keeps
  // only the part up to the first one that is not continuation syntax once
  // decoded (an invisible character, or one that normalizes to a blank or a
  // `>`), so the walk still counts a visible one (a fullwidth letter).
  const ESCAPED_CHAR = String.raw`%[cdCD][0-9a-fA-F]%[89abAB][0-9a-fA-F]|%[eE][0-9a-fA-F](?:%[89abAB][0-9a-fA-F]){2}|%[fF][0-7](?:%[89abAB][0-9a-fA-F]){3}`;
  const CONTINUATION = String.raw`(?:[^\S\r\n]|>|[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}\ufffc]|%(?:20|09|3[eE])|${ESCAPED_CHAR})`;
  // The continuation is taken whole (a lookahead and a back-reference: no
  // backtracking); `joined` checks for a blank line where it really ends.
  const JOIN = new RegExp(String.raw`\\?(?:\r\n|\r|\n)(?=(${CONTINUATION}*))\1`, "gu");
  const SEPARATOR = new RegExp(String.raw`[\u2028\u2029]${CONTINUATION}*`, "gu");
  /** The break, then each continuation unit, in order. */
  const UNIT = new RegExp(String.raw`^(?:\\?(?:\r\n|\r|\n)|[\u2028\u2029])|${CONTINUATION}`, "gu");
  /** Whether an escaped UTF-8 character is continuation syntax once decoded (the walk's decoding: overlong forms too): an invisible character, or one that normalizes to a blank or a `>` marker. */
  const escapedContinuation = (escaped: string): boolean => {
    const bytes = escaped.split("%").slice(1).map((hex) => parseInt(hex, 16));
    let point = (bytes[0] as number) & (0xff >> (bytes.length + 1));
    for (const next of bytes.slice(1)) point = (point << 6) | (next & 0x3f);
    if (point > 0x10ffff || (point >= 0xd800 && point <= 0xdfff)) return false;
    const char = String.fromCodePoint(point);
    return INVISIBLE.test(char) || /^(?:[^\S\r\n]|>)$/.test(char.normalize("NFKC"));
  };
  /**
   * A break and its continuation as one BREAK, up to the first escaped
   * character that is not continuation syntax: that one and the rest stay
   * as written. A line break whose continuation ends at another line break
   * is a blank line, never joined; that is checked where the continuation
   * really ends, after the trim.
   */
  const joined = (matched: string, ...rest: unknown[]): string => {
    let kept = 0;
    for (const unit of matched.match(UNIT) ?? []) {
      if (unit.length > 3 && unit.startsWith("%") && !escapedContinuation(unit)) break;
      kept += unit.length;
    }
    const whole = rest[rest.length - 1] as string;
    const after = kept < matched.length ? matched[kept] : whole[(rest[rest.length - 2] as number) + matched.length];
    if (!/^[\u2028\u2029]/.test(matched) && (after === "\n" || after === "\r")) return matched;
    return BREAK + matched.slice(kept);
  };
  const BREAK = "\u0001";
  const BASE32 = /^[a-z2-7]$/;
  /** What a construct can still hold after its `%` or `&`: hex digits, a name, `#`, `;`, and the blanks and `>` of a decoded line break. */
  const IN_CONSTRUCT = /^[0-9a-z#;>\s]$/;
  const PREFIX = "bat_";
  /**
   * Whether any reading of `text` holds a token: a linear walk over the
   * text with every partial match at once (state: how many of the 56
   * characters matched, and whether a construct is open). A `%` or `&`
   * opens a construct that stands for 0 to 3 token characters and takes
   * what can follow it, or is read as written; a complete escape outside
   * another construct stands for its value instead (an invisible one for
   * nothing), unless that value is `%`, `&`, a blank or a line break, which
   * can start more decoding; invisible characters,
   * Markdown marks and one line break are skipped (blanks too, before a
   * construct that can be a line break); any case; no edges.
   */
  const holds = (text: string | null | undefined): boolean => {
    if (!text || !/[_%&]|[^\x00-\x7f\u2026]/.test(text)) return false;
    const read = Array.from(text, (c) => (c.charCodeAt(0) < 0x80 ? c : c.normalize("NFKC")))
      .join("")
      .replace(SEPARATOR, joined)
      .replace(JOIN, joined);
    const seen = new Uint8Array(114);
    let active: number[] = [0];
    const chars = Array.from(read);
    /** States that a complete escape gives, by the index right after it. */
    const later = new Map<number, number[]>();
    const byteAt = (at: number): number => (chars[at] === "%" && /^[0-9a-f]{2}$/i.test(`${chars[at + 1] ?? ""}${chars[at + 2] ?? ""}`) ? parseInt(`${chars[at + 1]}${chars[at + 2]}`, 16) : -1);
    /**
     * The escape (one UTF-8 sequence) at `at`: its character and length; ""
     * for a malformed one, which no reading decodes (it shows as written);
     * or null when it is cut short (no two hex digits, or a sequence that
     * something other than an escape breaks), which stays a wildcard.
     */
    const escapeAt = (at: number): { value: string; length: number } | null => {
      const lead = byteAt(at);
      if (lead < 0) return null;
      if (lead < 0x80) return { value: String.fromCharCode(lead), length: 3 };
      const count = lead >= 0xc0 && lead <= 0xdf ? 2 : lead >= 0xe0 && lead <= 0xef ? 3 : lead >= 0xf0 && lead <= 0xf7 ? 4 : 0;
      if (count === 0) return { value: "", length: 3 };
      let point = lead & (0xff >> (count + 1));
      for (let k = 1; k < count; k += 1) {
        const next = byteAt(at + 3 * k);
        if (next < 0) return null;
        if (next < 0x80 || next > 0xbf) return { value: "", length: 3 };
        point = (point << 6) | (next & 0x3f);
      }
      if (point > 0x10ffff || (point >= 0xd800 && point <= 0xdfff)) return { value: "", length: 3 };
      return { value: String.fromCodePoint(point), length: 3 * count };
    };
    /** The states before a run of blanks: a line break, or a construct that can be one, after them makes the blanks hang before it. */
    let held: number[] | null = null;
    for (let i = 0; i <= chars.length; i += 1) {
      const given = later.get(i);
      if (given !== undefined) {
        active = [...new Set([...active, ...given])];
        if (given.some((state) => state >> 1 >= 56)) return true;
      }
      if (i === chars.length) break;
      const char = chars[i] as string;
      const c = char.toLowerCase();
      if (c === BREAK) {
        // Blanks before a line break hang there: the states before them go on.
        if (held !== null) active = [...new Set([...active, ...held])];
        held = null;
        continue;
      }
      // A blank (a line break left here is a blank line, which ends a run).
      if (/^[^\S\r\n]$/.test(c)) held ??= active;
      else {
        if (held !== null && (c === "%" || c === "&")) active = [...new Set([...active, ...held])];
        held = null;
      }
      const next: number[] = [];
      const add = (state: number): void => {
        if (seen[state] === 0) {
          seen[state] = 1;
          next.push(state);
        }
      };
      add(0);
      // Skipped: invisible characters and Markdown marks, an underscore among
      // them (the daemon's Markdown reading leaves mark runs out).
      const skipped = INVISIBLE.test(char) || c === "*" || c === "`" || c === "~" || c === "\\" || c === "_";
      if (skipped) for (const state of active) add(state);
      if (c === "_") {
        for (const state of active) if (state >> 1 === 3) add(8);
      } else if (!skipped) {
        const escape = c === "%" ? escapeAt(i) : null;
        const known = escape === null ? null : escape.value.normalize("NFKC").toLowerCase();
        // A known value that can start more decoding, or one of several characters, stays a wildcard.
        const exact = known !== null && !/^[%&\s]$/.test(known) && (known === "" || INVISIBLE.test(escape?.value ?? "") || known.length === 1);
        for (const state of active) {
          const k = state >> 1;
          if (exact && (state & 1) === 0 && escape !== null && known !== null) {
            // A malformed escape shows as written: only the characters after its `%` read on.
            // A decoded mark (a backslash too, G2-7) is skipped as a written one is.
            const afters: number[] = [];
            if (known !== "") {
              if (INVISIBLE.test(escape.value) || ["\\", "*", "`", "~", "_"].includes(known)) afters.push(state);
              if (k < 4 ? known === PREFIX[k] : BASE32.test(known)) afters.push((k + 1) * 2);
            }
            if (afters.length > 0) later.set(i + escape.length, [...(later.get(i + escape.length) ?? []), ...afters]);
          } else if (c === "%" || c === "&") for (let value = 0; value <= 3; value += 1) add(Math.min(56, k + value) * 2 + 1);
          if ((state & 1) === 1 && IN_CONSTRUCT.test(c)) add(state);
          if (k < 4 ? c === PREFIX[k] : BASE32.test(c)) add((k + 1) * 2);
        }
      }
      for (const state of next) seen[state] = 0;
      if (next.some((state) => state >> 1 >= 56)) return true;
      active = next;
    }
    return false;
  };
  const flag = (where: string): void => {
    try {
      report?.(where);
    } catch {
      // The page is going away.
    }
  };
  const editable = (node: Node): boolean => {
    const element = node instanceof Element ? node : node.parentElement;
    return element?.closest("[contenteditable]:not([contenteditable='false'])") != null;
  };
  const checkElement = (element: Element): void => {
    for (const attribute of Array.from(element.attributes)) if (holds(attribute.value)) flag(`attribute ${attribute.name}`);
    if ((element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) && holds(element.value)) flag(`value of ${element.localName}`);
  };
  /** Each node of `root`'s subtree once per batch: a subtree an earlier record of the batch walked is skipped (gate G7). */
  const checkTree = (root: Node, seen: WeakSet<Node>): void => {
    if (seen.has(root)) return;
    seen.add(root);
    if (root.nodeType === Node.TEXT_NODE) {
      if (!editable(root) && holds(root.nodeValue)) flag("text");
      return;
    }
    if (!(root instanceof Element)) return;
    checkElement(root);
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT, {
      acceptNode: (node) => (seen.has(node) ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT),
    });
    for (let next = walker.nextNode(); next !== null; next = walker.nextNode()) {
      seen.add(next);
      if (next.nodeType === Node.TEXT_NODE) {
        if (!editable(next) && holds(next.nodeValue)) flag("text");
      } else checkElement(next as Element);
    }
  };
  /** Every text node outside editable regions, in page order, joined with nothing between them. */
  const checkJoined = (): void => {
    if (document.body === null) return;
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    let joined = "";
    for (let next = walker.nextNode(); next !== null; next = walker.nextNode()) if (!editable(next)) joined += next.nodeValue ?? "";
    if (holds(joined)) flag("text joined across elements");
  };
  // Attribute writes, at once.
  const setAttribute = Element.prototype.setAttribute;
  Element.prototype.setAttribute = function (this: Element, name: string, value: string): void {
    if (holds(String(value))) flag(`attribute ${name}`);
    setAttribute.call(this, name, value);
  };
  // What a script writes to the clipboard.
  const clipboard = (window as unknown as { Clipboard?: { prototype: { writeText?: (text: string) => Promise<void> } } }).Clipboard?.prototype;
  const writeText = clipboard?.writeText;
  if (clipboard !== undefined && writeText !== undefined) {
    clipboard.writeText = function (this: unknown, text: string): Promise<void> {
      if (holds(String(text))) flag("clipboard");
      return writeText.call(this, text);
    };
  }
  const setData = DataTransfer.prototype.setData;
  DataTransfer.prototype.setData = function (this: DataTransfer, format: string, data: string): void {
    if (holds(String(data))) flag(`copy data ${format}`);
    setData.call(this, format, data);
  };
  // Script writes of a field's value (Solid sets `value` as a property, which no mutation records).
  for (const proto of [HTMLInputElement.prototype, HTMLTextAreaElement.prototype]) {
    const described = Object.getOwnPropertyDescriptor(proto, "value");
    if (described?.set === undefined || described.get === undefined) continue;
    const { get, set } = described;
    Object.defineProperty(proto, "value", {
      configurable: true,
      enumerable: described.enumerable,
      get(this: HTMLInputElement) {
        return get.call(this);
      },
      set(this: HTMLInputElement, next: string) {
        const before = get.call(this);
        set.call(this, next);
        // A controlled field writing back what was just typed is the viewer's own typing.
        if (String(next) !== before && holds(String(next))) flag(`value of ${this.localName}`);
      },
    });
  }
  new MutationObserver((records) => {
    // Text that stops being editable (`contenteditable` set to "false" or
    // removed) is the page's now: its subtree and the joined text are checked
    // again (PR #127 re-check 2).
    const editableChanged = (record: MutationRecord): boolean => record.type === "attributes" && record.attributeName === "contenteditable";
    const seen = new WeakSet<Node>();
    let joined = false;
    for (const record of records) {
      if (record.type === "childList") {
        record.addedNodes.forEach((node) => checkTree(node, seen));
        // A removal alone (a separator between two text parts) can join a token too.
        joined ||= record.addedNodes.length > 0 || record.removedNodes.length > 0;
      } else if (record.type === "characterData") {
        if (!editable(record.target) && holds(record.target.nodeValue)) flag("text");
        joined = true;
      } else if (record.type === "attributes" && record.target instanceof Element && record.attributeName !== null) {
        if (holds(record.target.getAttribute(record.attributeName))) flag(`attribute ${record.attributeName}`);
        if (editableChanged(record)) {
          checkTree(record.target, seen);
          joined = true;
        }
      }
    }
    // In this callback, before a later task can take a split token away (gate G6).
    if (joined) checkJoined();
  }).observe(document, { childList: true, subtree: true, characterData: true, attributes: true });
}

/**
 * Installs the backstop on `context`, for every page it opens; returns where
 * it found tokens, which `expectQuiet` checks. The fixture does this for the
 * test's own context; a test that opens another (a second identity) calls it
 * for that one too.
 */
export async function installBackstop(context: BrowserContext): Promise<string[]> {
  const hits: string[] = [];
  await context.exposeBinding("__boardTokenBackstop", (_source, where: unknown) => {
    hits.push(typeof where === "string" ? where : "unknown");
  });
  await context.addInitScript(observe);
  return hits;
}

/** Fails when the backstop found a token. Labels only: where a token showed, never what it was. */
export function expectQuiet(hits: readonly string[]): void {
  expect(hits.length === 0, `a sign-in token reached the page (${[...new Set(hits)].join(", ")})`).toBe(true);
}

/**
 * Returns once every flag the page raised so far is in `hits`. The page calls the flag
 * binding once more, two frames later, and waits for the answer. Calls reach the test in
 * the order they were made, so the flags before this call are in `hits` when it returns.
 * The call's own entry is taken out of `hits`.
 */
export async function flagsArrived(page: Page, hits: string[]): Promise<void> {
  const label = "fence";
  await page.evaluate(async (where) => {
    await new Promise<void>((done) => requestAnimationFrame(() => requestAnimationFrame(() => done())));
    await (window as unknown as { __boardTokenBackstop: (where: string) => Promise<void> }).__boardTokenBackstop(where);
  }, label);
  const at = hits.lastIndexOf(label);
  expect(at, "the fence reached the test").toBeGreaterThanOrEqual(0);
  hits.splice(at, 1);
}

/**
 * Lets route handlers still in flight end without failing the test once
 * `context` closes: closing disposes the responses they fetched. Call it
 * after a test's last step, before the close.
 */
export async function quietRoutes(context: BrowserContext): Promise<void> {
  await Promise.all([context, ...context.pages()].map((target) => target.unrouteAll({ behavior: "ignoreErrors" })));
}

export const test = base.extend<{ tokenBackstop: string[] }>({
  tokenBackstop: [
    async ({ context }, use) => {
      const hits = await installBackstop(context);
      await use(hits);
      await quietRoutes(context);
      expectQuiet(hits);
    },
    { auto: true },
  ],
});
