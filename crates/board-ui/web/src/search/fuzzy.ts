// The fuzzy matcher (docs/design/search.md): one query
// against one text, with a score for ranking and the matched spans for
// highlighting. Pure, framework-agnostic and standalone, so the omni-search,
// the type-to-filter and the command palette share it.
//
// A query is split into words; every word must match the text, by the best
// of these (higher scores first):
//
//   exact text      1000   the whole text is the query
//   prefix           900   the text starts with the word
//   word prefix      800   a word of the text starts with it
//   substring        700   it appears inside a word
//   subsequence   ~300–500 its letters appear in order (3+ letters), closer
//                          and on word starts scoring higher
//   typo          ~150–250 a word of the text is one edit away (4+ letters;
//                          two edits from 8), a swap counting as one
//
// A query whose words all match scores their mean, and the whole query as
// one substring of the text lifts it to that tier. Case is ignored, per code
// point (Unicode lowercase), and the spans index the original text.

/** A span `[start, end)` of the original text, in UTF-16 code units. */
export type Span = readonly [number, number];

export interface FuzzyMatch {
  /** Higher is better; comparable across texts for one query. */
  score: number;
  /** The matched spans, sorted and merged, for highlighting. */
  spans: Span[];
}

export const SCORE = {
  exact: 1000,
  prefix: 900,
  wordPrefix: 800,
  substring: 700,
  subsequence: 500,
  typo: 250,
} as const;

/** A query prepared once for many texts: its words, lowercased. */
export interface FuzzyQuery {
  /** The trimmed, lowercased query with single spaces. */
  text: string;
  words: string[];
}

/** Prepares a query; null when it is blank. */
export function prepare(query: string): FuzzyQuery | null {
  const text = foldText(query.trim().replace(/\s+/g, " "));
  if (text === "") return null;
  return { text, words: text.split(" ") };
}

/** A text lowercased per code point, with where each lowered unit came from. */
export interface Folded {
  text: string;
  /** The original UTF-16 offset of each code unit of `text` (plus the end). */
  origin: number[];
  /** Offsets in `text` where a word starts. */
  starts: number[];
}

const WORD_CHAR = /[\p{L}\p{N}]/u;

/**
 * One code point lowercased to one code point, the same for a query and a
 * text: the first point of its lowercase (`İ` is `i`), and the final sigma
 * as `σ`, so a word folds the same wherever it stands. Spans map back exactly.
 */
function lowerPoint(point: string): string {
  const one = [...point.toLowerCase()][0] ?? point;
  return one === "ς" ? "σ" : one;
}

/** A text folded as the matcher compares it (see `lowerPoint`). */
export function foldText(text: string): string {
  let folded = "";
  for (const point of text) folded += lowerPoint(point);
  return folded;
}

function fold(text: string): Folded {
  let lowered = "";
  const origin: number[] = [];
  let offset = 0;
  for (const point of text) {
    const one = lowerPoint(point);
    for (let i = 0; i < one.length; i += 1) origin.push(offset);
    lowered += one;
    offset += point.length;
  }
  origin.push(offset);
  const starts: number[] = [];
  let before = false;
  for (let i = 0; i < lowered.length; i += 1) {
    const here = WORD_CHAR.test(lowered[i] ?? "");
    if (here && !before) starts.push(i);
    before = here;
  }
  return { text: lowered, origin, starts };
}

const toOriginal = (folded: Folded, start: number, end: number): Span => [folded.origin[start] ?? 0, folded.origin[end] ?? folded.origin.length - 1];

/** The span after a word start that a word covers: up to the next non-word character. */
function wordEnd(folded: Folded, start: number): number {
  let end = start;
  while (end < folded.text.length && WORD_CHAR.test(folded.text[end] ?? "")) end += 1;
  return end;
}

/** Optimal-string-alignment distance (insert, delete, substitute, swap adjacent), capped. */
function editDistance(a: string, b: string, cap: number): number {
  if (Math.abs(a.length - b.length) > cap) return cap + 1;
  const rows: number[][] = [];
  for (let i = 0; i <= a.length; i += 1) {
    rows.push([i]);
  }
  for (let j = 1; j <= b.length; j += 1) (rows[0] as number[])[j] = j;
  for (let i = 1; i <= a.length; i += 1) {
    const row = rows[i] as number[];
    let best = Number.POSITIVE_INFINITY;
    for (let j = 1; j <= b.length; j += 1) {
      const cost = a[i - 1] === b[j - 1] ? 0 : 1;
      const above = rows[i - 1] as number[];
      let value = Math.min((above[j] ?? 0) + 1, (row[j - 1] ?? 0) + 1, (above[j - 1] ?? 0) + cost);
      if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) value = Math.min(value, ((rows[i - 2] as number[])[j - 2] ?? 0) + 1);
      row[j] = value;
      best = Math.min(best, value);
    }
    if (best > cap) return cap + 1;
  }
  return (rows[a.length] as number[])[b.length] ?? cap + 1;
}

interface WordMatch {
  score: number;
  spans: Array<[number, number]>;
}

/** One query word against a folded text (spans in folded offsets). */
function matchWord(word: string, folded: Folded): WordMatch | null {
  const text = folded.text;
  // Contiguous: the earliest word-start occurrence, else the first anywhere.
  let first = -1;
  let atStart = -1;
  for (let at = text.indexOf(word); at >= 0; at = text.indexOf(word, at + 1)) {
    if (first < 0) first = at;
    if (folded.starts.includes(at)) {
      atStart = at;
      break;
    }
  }
  if (atStart === 0) return { score: SCORE.prefix - Math.min(50, text.length - word.length), spans: [[0, word.length]] };
  if (atStart > 0) return { score: SCORE.wordPrefix - Math.min(50, atStart), spans: [[atStart, atStart + word.length]] };
  if (first >= 0) return { score: SCORE.substring - Math.min(50, first), spans: [[first, first + word.length]] };
  // Subsequence, for three or more letters: greedy, preferring word starts.
  if (word.length >= 3) {
    const spans: Array<[number, number]> = [];
    let at = 0;
    let gaps = 0;
    let onStarts = 0;
    let ok = true;
    for (const ch of word) {
      // Prefer the next word start holding this letter, if it comes before any plain hit far away.
      const plain = text.indexOf(ch, at);
      if (plain < 0) {
        ok = false;
        break;
      }
      const start = folded.starts.find((s) => s >= at && text[s] === ch);
      const pick = start !== undefined && start - plain <= 3 ? start : plain;
      if (pick === start) onStarts += 1;
      const last = spans[spans.length - 1];
      if (last !== undefined && last[1] === pick) last[1] = pick + 1;
      else {
        if (last !== undefined) gaps += pick - last[1];
        spans.push([pick, pick + 1]);
      }
      at = pick + 1;
    }
    // A spread-out subsequence is noise: its span stays within four letters per query letter.
    const spread = ok && spans.length > 0 ? (spans[spans.length - 1]?.[1] ?? 0) - (spans[0]?.[0] ?? 0) : Infinity;
    if (ok && spread <= word.length * 4) {
      const score = SCORE.subsequence - 20 * (spans.length - 1) - gaps + 15 * onStarts;
      return { score: Math.max(SCORE.typo + 51, Math.min(SCORE.substring - 51, score)), spans };
    }
  }
  // A typo: a word of the text (or its start, as long as the query word) within the edit budget.
  if (word.length >= 4) {
    const cap = word.length >= 8 ? 2 : 1;
    let best: WordMatch | null = null;
    for (const start of folded.starts) {
      const end = wordEnd(folded, start);
      const whole = text.slice(start, end);
      const candidates = [whole];
      if (whole.length > word.length) candidates.push(whole.slice(0, word.length));
      if (whole.length > word.length + 1) candidates.push(whole.slice(0, word.length + 1));
      for (const candidate of candidates) {
        if (candidate.length < word.length - cap) continue;
        const distance = editDistance(word, candidate, cap);
        if (distance <= cap) {
          const score = SCORE.typo - 50 * (distance - 1) - Math.min(40, start);
          if (best === null || score > best.score) best = { score, spans: [[start, start + candidate.length]] };
        }
      }
    }
    return best;
  }
  return null;
}

function mergeSpans(spans: Array<[number, number]>): Array<[number, number]> {
  const sorted = [...spans].sort((a, b) => a[0] - b[0]);
  const merged: Array<[number, number]> = [];
  for (const span of sorted) {
    const last = merged[merged.length - 1];
    if (last !== undefined && span[0] <= last[1]) last[1] = Math.max(last[1], span[1]);
    else merged.push([span[0], span[1]]);
  }
  return merged;
}

/** Matches a prepared query against a text; null when some word does not match. */
export function matchPrepared(query: FuzzyQuery, text: string, cache?: Map<string, Folded>): FuzzyMatch | null {
  let folded = cache?.get(text);
  if (folded === undefined) {
    folded = fold(text);
    cache?.set(text, folded);
  }
  if (folded.text === query.text) return { score: SCORE.exact, spans: [[0, text.length]] };
  // The whole query as one substring lifts it to that tier.
  if (query.words.length > 1) {
    const whole = matchWord(query.text, folded);
    if (whole !== null && whole.score >= SCORE.substring - 50) {
      return { score: whole.score, spans: whole.spans.map(([s, e]) => toOriginal(folded, s, e) as [number, number]) };
    }
  }
  let total = 0;
  const spans: Array<[number, number]> = [];
  for (const word of query.words) {
    const found = matchWord(word, folded);
    if (found === null) return null;
    total += found.score;
    spans.push(...found.spans);
  }
  return {
    score: total / query.words.length,
    spans: mergeSpans(spans).map(([s, e]) => toOriginal(folded, s, e) as [number, number]),
  };
}

/** Matches a query against a text; null when it does not match (or the query is blank). */
export function fuzzy(query: string, text: string): FuzzyMatch | null {
  const prepared = prepare(query);
  return prepared === null ? null : matchPrepared(prepared, text);
}

/** A text split around its matched spans, for rendering marks. */
export function splitSpans(text: string, spans: readonly Span[]): Array<{ text: string; match: boolean }> {
  const parts: Array<{ text: string; match: boolean }> = [];
  let at = 0;
  for (const [start, end] of spans) {
    if (start > at) parts.push({ text: text.slice(at, start), match: false });
    if (end > start) parts.push({ text: text.slice(start, end), match: true });
    at = Math.max(at, end);
  }
  if (at < text.length) parts.push({ text: text.slice(at), match: false });
  return parts;
}
