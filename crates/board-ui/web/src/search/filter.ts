// The omni-search's filter in place, a lazy chunk: the views
// load it on the first non-empty query, so the fuzzy matcher never weighs on
// the first load (the owner's 80 KB budget).
import type { ItemCard } from "../api/types";
import { cardText, matchCard } from "./cards";
import { prepare } from "./fuzzy";

/** Whether a card on a board matches; built once per query. */
export type CardFilter = (card: ItemCard, slug: string, labelName: (id: string) => string | undefined) => boolean;

/** The filter for a query; null when it is blank. */
export function cardFilter(query: string): CardFilter | null {
  const prepared = prepare(query);
  if (prepared === null) return null;
  return (card, slug, labelName) => matchCard(prepared, cardText(card, slug, labelName)) !== null;
}
