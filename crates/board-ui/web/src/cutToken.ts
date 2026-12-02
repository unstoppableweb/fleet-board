// Where a cut text ends inside a token (gate G5): its own
// module, so only the lazy chunks that cut text (the attachment preview, a
// resolved thread's line) carry it, never the first load.
import { decodedView, redactEdits } from "./safeLinks";

/**
 * How far back from the end, in the redactor's view (where invisible
 * characters take no room), a token that the read cut can start: each of
 * its 56 characters as a long construct, with a broken line between two.
 */
const OPEN_REACH = 4096;
/** The probe that stands for the rest of a cut token: any of its 1 to 52 missing body characters. */
const PROBE = "a".repeat(52);

/**
 * Where, in `text` as written, a token starts that `text` ends inside (a
 * read or an excerpt cut it), or null. The redactor itself decides (gate
 * G5): the text's tail is redacted once with each length of probe after
 * it, and an edit that runs past the cut starts the cut, so a cut text
 * never shows part of what the redactor would hide, whatever its reading,
 * however long the invisible characters in the token are. With `markdown`,
 * it reads in both readings (a capped preview of any text).
 */
export function cutTokenStart(text: string, markdown = false): number | null {
  const view = decodedView(text, null, true, true);
  if (view === null) return null;
  // The cut can fall inside the blanks before a line break or right after a
  // hard break's `\`: the probe goes on before them, as the line's
  // next part would (fail closed).
  let kept = view.text.length;
  while (kept > 0 && /^[^\S\r\n]$|^\\$/.test(view.text[kept - 1] as string)) kept -= 1;
  if (kept === 0) return null;
  // The reach counts in each reading's own view: the Markdown reading leaves
  // a mark run of any length out, so its window can start earlier.
  const markdownView = markdown ? decodedView(text, null, true, true, false, true) : null;
  const from = Math.min(view.from[Math.max(0, kept - OPEN_REACH)] as number, markdownView?.from[Math.max(0, markdownView.text.length - OPEN_REACH)] ?? Number.POSITIVE_INFINITY);
  const tail = text.slice(from, (view.from[kept - 1] as number) + (view.width[kept - 1] as number));
  let open: number | null = null;
  for (let length = 1; length <= PROBE.length; length += 1) {
    for (const e of redactEdits(tail + PROBE.slice(0, length), null, markdown)) {
      if (e.start < tail.length && e.start + e.removed > tail.length) open = Math.min(open ?? e.start, e.start);
    }
  }
  return open === null ? null : from + open;
}
