// The omni-search's filter in place, a lazy chunk: the views
// load it on the first non-empty query, so the fuzzy matcher never weighs on
// the first load (the owner's 80 KB budget).
import type { ItemCard } from "../api/types";
import { cardText, matchCard } from "./cards";
import { prepare, type Folded, type FuzzyQuery } from "./fuzzy";

/** Whether a card on a board matches; built once per query. */
export type CardFilter = (card: ItemCard, slug: string, labelName: (id: string) => string | undefined) => boolean;

interface Entry {
  version: number;
  slug: string;
  names: (string | undefined)[];
  fields: Map<string, Folded>;
  query?: FuzzyQuery;
  matched: boolean;
}

let cards = new WeakMap<ItemCard, Entry>();

/** The filter for a query; null when it is blank. */
export function cardFilter(query: string): CardFilter | null {
  const prepared = prepare(query);
  if (prepared === null) {
    cards = new WeakMap();
    return null;
  }
  return (card, slug, labelName) => {
    let entry = cards.get(card);
    if (!entry || entry.version !== card.version || entry.slug !== slug ||
        (card.labels?.length ?? 0) !== entry.names.length ||
        card.labels?.some((id, index) => labelName(id) !== entry?.names[index])) {
      entry = { version: card.version, slug, names: card.labels?.map(labelName) ?? [], fields: new Map(), matched: false };
      cards.set(card, entry);
    }
    if (entry.query !== prepared) {
      entry.matched = matchCard(prepared, cardText(card, slug, labelName), entry.fields) !== null;
      entry.query = prepared;
    }
    return entry.matched;
  };
}
