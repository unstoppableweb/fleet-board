// Unique element ids for the primitives' ARIA wiring (labels, descriptions,
// active descendants). Stable per component instance.
let next = 0;

/** A fresh id with a readable prefix (`ui-menu-3`). */
export function uid(prefix: string): string {
  next += 1;
  return `ui-${prefix}-${next}`;
}
