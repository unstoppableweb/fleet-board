// Addresses for history writes (`replaceState`, `pushState`). Each one is
// absolute, with this page's own origin: a path alone that starts with `//`
// (a page opened as `http://<listener>//other.example/`) reads as another
// origin, and history refuses it (a SecurityError) — the token strip would
// then leave a `#token=` in the address and the history (PR #93 gate).
import { redactText } from "./safeLinks";

/**
 * This page's address with `tail` (`?query#hash`, either part optional)
 * after its path, absolute with its own origin. The path and the tail are
 * redacted (the exact-reading spec): a crafted link's search or route never
 * goes back into the address or the history.
 */
export function here(tail: string): string {
  return `${location.origin}${redactText(`${location.pathname}${tail}`)}`;
}
