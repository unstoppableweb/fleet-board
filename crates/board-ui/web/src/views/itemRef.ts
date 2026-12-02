// A typed task reference test, shared by the item pickers' callers without the
// picker itself: Relations loads `ItemPicker` on demand, so a
// typical task open does not load the picker for this one check.

/** A typed reference (`12`, `#12`, `ops#12`), not title text: a board needs its `#` (`release2` is a title). */
export function looksLikeRef(text: string): boolean {
  return /^(?:#?\d+|[\w-]+#\d+)$/.test(text.trim());
}
