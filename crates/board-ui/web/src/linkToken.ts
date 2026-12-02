// Finding `token=` parameters in a URL's fragment or query, in the spellings
// a browser or a careless copy can produce: any position,
// separators `&`, `&amp;`, `?` and their percent-encoded forms (`%26`,
// `%3f`), the key in any case or percent-encoded (`%74oken`), and malformed
// escapes. Not recognised, and so neither adopted nor neutralised: an
// encoded `=` (`token%3D`), `;` separators, and a parameter after a second
// `#`. Used to strip every access token from the address
// (`api/client.ts`) and to find the token values that rendered text
// redacts (`safeLinks.ts`). In the entry chunk: framework-agnostic and small.

/** Separators between parameters, kept by `split` (the capture group) so the rest can be rebuilt as written. */
const SEPARATOR = /(&amp;|&|\?|%26|%3f)/i;

/**
 * How far a token value runs when it is redacted: `board` issues `bat_` and
 * lowercase base32, and a value may be percent-encoded, so word characters,
 * `-` and `%`. What follows (`)`, `]`, a quote, a sentence's `.`, ...) is
 * kept. A leading `…` is a value already redacted, so redacting twice
 * changes nothing.
 */
const VALUE = /^…?(?:[\w-]|\\\S|%(?!2[36]|3[df]))*/i;

/** `decodeURIComponent`, or null for a malformed escape (never throws). */
export function decodePart(text: string): string | null {
  try {
    return decodeURIComponent(text);
  } catch {
    return null;
  }
}

/** A `token=` parameter: its decoded value (null when malformed), and whether it is written the one way `board web` writes it. */
export interface FoundToken {
  value: string | null;
  canonical: boolean;
  /** Where its value (`VALUE`: what redaction replaces) starts and ends in the scanned part. */
  start: number;
  end: number;
}

/**
 * Scans `part` (a fragment without `#`, or a query without `?`) for `token=`
 * parameters: `rest` is `part` without any of them, as written otherwise, and
 * each found token carries its value's exact range in `part` (`VALUE`: what
 * redaction replaces): the one scanner that both recognises a token and says
 * what to redact (PR #90's gate). Canonical means `token=` exactly, first or
 * after a plain `&`.
 */
export function scanTokens(part: string): { rest: string; found: FoundToken[] } {
  const pieces = part.split(SEPARATOR);
  const found: FoundToken[] = [];
  const kept: string[] = [];
  let offset = 0;
  for (let i = 0; i < pieces.length; i += 2) {
    const piece = pieces[i] ?? "";
    const separator = i === 0 ? "" : (pieces[i - 1] ?? "");
    offset += separator.length;
    const pieceAt = offset;
    offset += piece.length;
    const eq = piece.indexOf("=");
    const rawKey = eq < 0 ? "" : piece.slice(0, eq);
    const key = (decodePart(rawKey) ?? rawKey).toLowerCase().replace(/^amp;/, "");
    if (eq >= 0 && key === "token") {
      const value = piece.slice(eq + 1);
      const run = VALUE.exec(value)?.[0].length ?? 0;
      found.push({ value: decodePart(value), canonical: rawKey === "token" && (separator === "" || separator === "&"), start: pieceAt + eq + 1, end: pieceAt + eq + 1 + run });
    } else {
      // The first piece kept is written without the separator that came before it.
      kept.push((kept.length === 0 ? "" : separator) + piece);
    }
  }
  return { rest: kept.join(""), found };
}

/** `url` with every token parameter removed from its fragment and query (an address safe to put back in the bar). */
export function scrubUrl(url: string): string {
  try {
    const parsed = new URL(url);
    const query = scanTokens(parsed.search.slice(1)).rest;
    const hash = scanTokens(parsed.hash.slice(1)).rest;
    return parsed.pathname + (query ? `?${query}` : "") + (hash ? `#${hash}` : "");
  } catch {
    return "/";
  }
}
