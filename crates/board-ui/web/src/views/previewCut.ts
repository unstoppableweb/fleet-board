// A capped text preview's cut: its own module, so the
// attachment preview's lazy chunk carries it and the token-redaction tests
// (markdown.test.ts) reach it without a DOM.
import { TEXT_PREVIEW_MAX } from "../store/attachmentPreview";
import type { PreviewKind } from "../store/attachments";
import { cutTokenStart } from "../cutToken";
import { decodedView, mayRedact, redactEdits, redactTracked, type View } from "../safeLinks";

/**
 * Bytes read past the preview's cap, and the characters then withheld from
 * its end (PR #106 gate): a token that the cap would cut is read whole and
 * redacted, and whatever the read itself cuts (an incomplete candidate can
 * only be at its end) is never shown. Without invisible characters or
 * indentation, the longest form the scanner accepts is about 663 characters
 * (each character percent-encoded, with a break between two of them,
 * Opus N2), so the withheld tail is longer than that, and
 * shorter than the over-read. Invisible runs and indentation make a token's
 * form as long as they are, so the cut also comes before any token that the
 * read ends inside (`openToken`, the #148 gate, Codex 2).
 */
export const PREVIEW_OVERREAD = 1024;
const PREVIEW_WITHHELD = 768;

/**
 * Where the shown text must end before a token or a construct that `text`
 * ends inside (a capped read cut it), or null. The U+FFFD that a character
 * cut in two decodes to is left out first. Then the decoder says where a
 * construct starts that the read's end leaves unfinished after its steps
 * (`View.unfinished`: an escape, a reference, or one that an escape reveals):
 * the text from there is unknown, so it is never shown (fail closed), and
 * the redactor decides where a token starts in the text before it, in both
 * readings (`cutTokenStart`, gate G5).
 */
function openToken(text: string): number | null {
  let end = text.length;
  while (end > 0 && text[end - 1] === "\ufffd") end -= 1;
  // A later pass can build on a construct that an earlier pass left
  // unfinished (an escape byte whose `%` is a cut reference, an escaped `&`
  // whose digits are). Each step cuts before the earliest unfinished
  // construct and reads the text again, at most once per pass, so the work
  // stays linear; a text still unfinished after that shows nothing.
  let unfinished = -1;
  for (let step = 0; ; step += 1) {
    const at = (decodedView(text.slice(0, end), null, true) as View).unfinished;
    if (at < 0) break;
    if (step === 3) return 0;
    end = unfinished = at;
  }
  return cutTokenStart(text.slice(0, end), true) ?? (unfinished < 0 ? null : unfinished);
}

/**
 * Where Markdown may be cut at or before `at`: right after the last blank
 * line (a line of spaces or tabs, or none) before it, so no paragraph is
 * cut in two (PR #127 re-check). Markup (a link, a code span, emphasis) can
 * split a token so that the source scan doesn't see it and only the
 * rendered text holds it whole, and a construct the cut breaks shows its
 * parts as text; no such construct crosses a blank line, so a cut there
 * leaves out whole whatever would cross it. A fenced code block can cross
 * one, but its text is literal and the source scan sees its tokens. With
 * no blank line before `at`, nothing is shown ("Show all" renders it whole).
 * `text` has LF line endings only (the caller unifies them), so a blank
 * line is two LFs with only spaces or tabs between: a CRLF (inside a link
 * title, say) is one line break, never a blank line (PR #127 re-check 2).
 */
function markdownCut(text: string, at: number): number {
  const blank = /(?:^|\n)[ \t]*\n/g;
  const head = text.slice(0, at);
  let cut = 0;
  for (let found = blank.exec(head); found !== null; found = blank.exec(head)) {
    cut = found.index + found[0].length;
    // An empty match can't happen (a line break ends each one), but never loop on one.
    if (found[0].length === 0) blank.lastIndex += 1;
  }
  return cut;
}

/**
 * A cut preview's text: redacted whole (both readings), then at most the
 * preview's 256 KB, never its withheld tail; Markdown at a safe boundary.
 * Cut the preview at a boundary that all three reads agree on.
 */
export function withheldTail(text: string, kind: PreviewKind): string {
  // Both readings, as the daemon reads all text: a body that inline marks split is hidden in plain text too.
  const { text: redacted, at: mapOffset } = redactTracked(text, true);
  const open = openToken(text);
  const redactedOpen = redacted === text ? open : openToken(redacted);
  const end = Math.min(text.length - PREVIEW_WITHHELD, open ?? Infinity);
  const cut = Math.max(0, Math.min(TEXT_PREVIEW_MAX, mapOffset(Math.max(0, end)), redacted.length - PREVIEW_WITHHELD, redactedOpen ?? Infinity));
  const probed = (cut === redacted.length ? redactedOpen : openToken(redacted.slice(0, cut))) ?? cut;
  // Cut the preview at a span boundary of the redacted text.
  const span = mayRedact(redacted) ? redactEdits(redacted, null, true).find((e) => e.start < probed && probed < e.start + e.removed) : undefined;
  const at = span?.start ?? probed;
  if (kind !== "markdown") return redacted.slice(0, at);
  // Markdown with its line endings unified to LF after the redaction (the renderer reads CRLF and CR as LF).
  const shown = redacted.slice(0, at).replace(/\r\n?/g, "\n");
  return shown.slice(0, markdownCut(shown, shown.length));
}

/** The text the page shows. */
export function redactShown(read: string, whole: boolean): string {
  const once = redactTracked(read, true).text;
  return whole ? redactTracked(once, true).text : once;
}
