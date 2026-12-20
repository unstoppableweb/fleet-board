// The Menu core's filtering (pure, no DOM): which rows match the filter
// text, and where the match is in a label, for highlighting. the
// fuzzy matcher (src/search/fuzzy.ts) can replace `matchesQuery` later.

/** What filtering reads from a row. */
export interface Filterable {
  label: string;
  /** Extra text the filter matches (a slug, an id). */
  keywords?: string;
  /** Show this row only when the filter is empty. */
  unfilteredOnly?: boolean;
}

/** Case-insensitive match of the filter in a label or its keywords. */
export function matchesQuery(item: Filterable, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (q === "") return true;
  return !item.unfilteredOnly && (item.label.toLowerCase().includes(q) || (item.keywords ?? "").toLowerCase().includes(q));
}

/** A label split around the first match of the filter, for highlighting. */
export function highlight(label: string, query: string): { before: string; match: string; after: string } | null {
  const q = query.trim().toLowerCase();
  if (q === "") return null;
  const at = label.toLowerCase().indexOf(q);
  if (at < 0) return null;
  return { before: label.slice(0, at), match: label.slice(at, at + q.length), after: label.slice(at + q.length) };
}
