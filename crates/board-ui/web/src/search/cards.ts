// Matching a task or project card: the omni-search's view of
// a card is its title first, then its ref (`web#12`, `#12`, its key), its
// labels, its owner and its pull-request references. Every word of the query
// must match one of them; the title counts fully and the others less, so a
// title match outranks a label or owner match. A ref typed exactly wins over
// everything. Pure; the views build `CardText` from their stores.
import type { ItemCard } from "../api/types";
import { foldText, matchPrepared, SCORE, type Folded, type FuzzyQuery, type Span } from "./fuzzy";

/** The text of a card the omni-search matches. */
export interface CardText {
  title: string;
  /** The board's slug (`web`), for `web#12`. */
  slug: string;
  number: number;
  key?: string;
  labels?: readonly string[];
  owner?: string;
  pullRequests?: readonly string[];
}

export interface CardMatch {
  score: number;
  /** The title's matched spans, for highlighting. */
  titleSpans: Span[];
}

/** An exact ref (`#12`, `12`, `web#12`) or key outranks any text match. */
const REF_SCORE = SCORE.exact + 100;
const KEY_SCORE = SCORE.exact + 50;
/** How much a label, owner or PR match counts against a title match. */
const SIDE_WEIGHT = 0.6;

const single = (word: string): FuzzyQuery => ({ text: word, words: [word] });

/** Matches a prepared query against a card; null when it does not match. */
export function matchCard(query: FuzzyQuery, card: CardText, cache?: Map<string, Folded>): CardMatch | null {
  const text = query.text;
  // A ref: `#12` or `12` is this board's item 12; `web#12` names the board too.
  const ref = /^(?:([^\s#]+)#|#)?(\d{1,16})$/.exec(text);
  if (ref?.[2] !== undefined && Number(ref[2]) === card.number && (ref[1] === undefined || ref[1] === foldText(card.slug))) {
    return { score: REF_SCORE, titleSpans: [] };
  }
  const key = card.key === undefined ? undefined : foldText(card.key);
  if (key !== undefined && key === text) return { score: KEY_SCORE, titleSpans: [] };
  // The title against the whole query (a multi-word phrase keeps its tier).
  const whole = matchPrepared(query, card.title, cache);
  if (whole !== null && whole.score >= SCORE.substring - 50) return { score: whole.score, titleSpans: whole.spans };
  // Otherwise every word must match some field: the title fully, the rest weighted.
  let total = 0;
  const titleSpans: Span[] = [];
  for (const word of query.words) {
    const q = single(word);
    let best = 0;
    const inTitle = query.words.length === 1 ? whole : matchPrepared(q, card.title, cache);
    if (inTitle !== null) {
      best = inTitle.score;
      titleSpans.push(...inTitle.spans);
    }
    const side = [...(card.labels ?? []), card.owner ?? "", ...(card.pullRequests ?? []), card.key ?? "", `${card.slug}#${card.number}`];
    for (const value of side) {
      if (value === "") continue;
      const found = matchPrepared(q, value, cache);
      if (found !== null) best = Math.max(best, found.score * SIDE_WEIGHT);
    }
    if (best === 0) return null;
    total += best;
  }
  const sorted = [...titleSpans].sort((a, b) => a[0] - b[0]);
  const merged: Array<[number, number]> = [];
  for (const [start, end] of sorted) {
    const last = merged[merged.length - 1];
    if (last !== undefined && start <= last[1]) last[1] = Math.max(last[1], end);
    else merged.push([start, end]);
  }
  return { score: Math.max(total / query.words.length, whole?.score ?? 0), titleSpans: merged };
}

/** A card's text for matching, from what a view knows: its board's slug and label names. */
export function cardText(card: ItemCard, slug: string, labelName: (id: string) => string | undefined): CardText {
  const labels: string[] = [];
  for (const id of card.labels ?? []) {
    const name = labelName(id);
    if (name !== undefined) labels.push(name);
  }
  return {
    title: card.title,
    slug,
    number: card.number,
    ...(card.key === undefined ? {} : { key: card.key }),
    labels,
    ...(card.owner === undefined ? {} : { owner: card.owner.name }),
    ...(card.pull_requests === undefined ? {} : { pullRequests: card.pull_requests }),
  };
}
