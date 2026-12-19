/**
 * One code point lowercased to one code point, the same for a query and a
 * text: the first point of its lowercase (`İ` is `i`), and the final sigma
 * as `σ`, so a word folds the same wherever it stands. Spans map back exactly.
 */
export function lowerPoint(point: string): string {
  const one = [...point.toLowerCase()][0] ?? point;
  return one === "ς" ? "σ" : one;
}

/** A text folded as the matcher compares it (see `lowerPoint`). */
export function foldText(text: string): string {
  let folded = "";
  for (const point of text) folded += lowerPoint(point);
  return folded;
}
