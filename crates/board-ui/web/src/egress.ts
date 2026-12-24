// The one way agent text leaves the page model (gate 2:
// G2-3, G2-5): the clipboard, the address and the history. Each string is
// redacted (the exact reading, plain, no piece edges) right before it goes
// out, after it is serialized. One module: a lazy chunk of its own for the
// clipboard write cost the typical open more than it saved (run 20). A
// structure test (markdown.test.ts) fails on any raw exit elsewhere in the
// app source.
import { here } from "./address";
import { redactText } from "./safeLinks";

/** `text` as it may leave the page: redacted. */
export function egressText(text: string): string {
  return redactText(text);
}

/** Writes `text` to the clipboard, redacted; rejects when the browser has no clipboard or refuses. */
export function writeClipboard(text: string): Promise<void> {
  const clipboard = navigator.clipboard as Clipboard | undefined;
  return clipboard === undefined ? Promise.reject(new Error("no clipboard")) : clipboard.writeText(egressText(text));
}

/** Sets a copy event's plain text, redacted. */
export function setClipboardData(data: DataTransfer, text: string): void {
  data.setData("text/plain", egressText(text));
}

/** A new history entry at this page's address with `tail` (`?query#hash`), redacted. */
export function pushAddress(state: unknown, tail: string): void {
  history.pushState(state, "", here(tail));
}

/** The current entry's state, and its address with `tail` when given, redacted. */
export function replaceAddress(state: unknown, tail?: string): void {
  if (tail === undefined) history.replaceState(state, "");
  else history.replaceState(state, "", here(tail));
}

/** Updates the current hash and keeps the entry's history state. */
export function replaceHash(hash: string): void {
  if (location.hash !== hash) replaceAddress(history.state, location.search + hash);
}

/** Moves to `hash` (a new entry and a `hashchange`, as an assignment does), redacted. */
export function setHash(hash: string): void {
  location.hash = egressText(hash);
}
