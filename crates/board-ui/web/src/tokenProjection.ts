// The editing projection: an editor that opens on
// agent-written text holding sign-in tokens shows each one as a labelled
// marker, `‹token hidden 1›`, and never the token. The raw values stay in the
// editor's memory only (the `restore` closure the editor holds: never the
// DOM, an attribute, storage or a log), and a save puts each marker still
// there back as its token, so saving untouched text keeps every token
// exactly. What is hidden is exactly what `redactText` hides (`redactEdits`:
// an access link's token value, a board-format token's 52 characters; the
// `bat_` prefix and the `token=` key stay). Pure and framework-agnostic;
// imported only by the lazy editors.
// An editor projects its text once, as it opens. The editors' lazy loaders
// wait for a load of the named references in flight
// (`tokenTableSettled`), so an editor opens on its text redacted with the table.
// (Not a top-level await here: one changed how the item panel's chunks
// split, and a typical open grew past its cap.) A projection made while a reference is pending hides the
// run around it as one marker, and the save puts it back exactly.
import { mayRedact, redactEdits } from "./safeLinks";

/** A marker as the editor shows it; its number names the hidden token. */
const MARKER = /‹token hidden ([1-9]\d{0,5})›/g;

/** The marker for hidden token `n`. */
export function tokenMarker(n: number): string {
  return `‹token hidden ${n}›`;
}

export interface Projection {
  /** The text the control shows: each token replaced by its marker. */
  readonly text: string;
  /** How many tokens are hidden (0: the text is shown as it is). */
  readonly hidden: number;
  /**
   * The text to save for `edited`: the first occurrence of each marker this
   * projection made is its raw token again. A deleted marker drops its token;
   * an edited marker, a second copy of one, and anything typed (a token the
   * viewer typed included) are saved as typed.
   */
  restore(edited: string): string;
}

const NOTHING_HIDDEN = (raw: string): Projection => ({ text: raw, hidden: 0, restore: (edited) => edited });

/**
 * `raw` as an editor shows it. Marker numbers the text already holds as
 * literal markers are skipped, so a literal `‹token hidden 1›` an agent wrote
 * is never mistaken for a hidden token, and the untouched round trip is
 * exact: `projectTokens(raw).restore(projectTokens(raw).text) === raw`.
 * `markdown`: the field holds Markdown (a description, board instructions).
 */
export function projectTokens(raw: string, markdown = false): Projection {
  // A Markdown field is read as Markdown too: marks that the page leaves out can split a token.
  const edits = mayRedact(raw) ? redactEdits(raw, null, markdown) : [];
  if (edits.length === 0) return NOTHING_HIDDEN(raw);
  const taken = new Set<string>();
  for (const m of raw.matchAll(MARKER)) taken.add(m[0]);
  const tokens = new Map<string, string>();
  let n = 0;
  let text = "";
  let last = 0;
  for (const e of edits) {
    let marker: string;
    do {
      n += 1;
      marker = tokenMarker(n);
    } while (taken.has(marker));
    tokens.set(marker, raw.slice(e.start, e.start + e.removed));
    text += raw.slice(last, e.start) + marker;
    last = e.start + e.removed;
  }
  text += raw.slice(last);
  return {
    text,
    hidden: tokens.size,
    restore: (edited) => {
      const seen = new Set<string>();
      return edited.replace(MARKER, (marker) => {
        const value = tokens.get(marker);
        if (value === undefined || seen.has(marker)) return marker;
        seen.add(marker);
        return value;
      });
    },
  };
}

/** The note under an editor that hides `n` tokens (n ≥ 1). */
export function hiddenNote(n: number): string {
  return n === 1
    ? "1 sign-in token is hidden while you edit; it's kept unless you delete its marker."
    : `${n} sign-in tokens are hidden while you edit; they're kept unless you delete their markers.`;
}
