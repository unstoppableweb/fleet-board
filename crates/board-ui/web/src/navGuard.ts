// Unsaved drafts ask before they are lost (Linear asks before
// leaving an unsaved comment too). Every editor holding a draft that a
// navigation or a session switch would drop registers it here: a dirty check
// and the place to name in the question (a board settings section, "a
// comment", "the description", "the title", "the new task"). App consults the
// registry on every hash change it did not make itself, on in-app link clicks
// and before a session switch, and shows one confirmation naming every dirty
// place ("Discard unsaved changes?", a lazy chunk). Framework-agnostic and in
// the entry chunk: App needs it before any lazy editor loads.
import { setHash } from "./egress";

/** Where the viewer asked to go while drafts were unsaved, and what Discard then does instead of going there (App's adoption of a pasted link, a refused Back redone). */
export interface Leave {
  to: string;
  proceed?: () => void;
  focusOnCancel?: () => void;
}

interface Draft {
  place: string;
  dirty: () => boolean;
  /** Kept for the page's life wherever the viewer goes (a structured answer's draft): only a reload or closing the tab loses it. */
  unloadOnly: boolean;
  onDiscard?: () => void;
}

/** Every mounted editor's draft, in the order they registered. */
const drafts = new Set<Draft>();
const watchers = new Set<() => void>();
export const notifyDraftsChanged = (): void => {
  for (const watch of watchers) watch();
};

/**
 * Registers an editor's draft: `place` names it in the question, `dirty` says whether leaving would lose something.
 * `scope` "unload": a draft the page keeps wherever the viewer goes, which only a reload or closing the tab loses
 * (the browser's warning, never the in-app question). Returns its removal.
 */
export function registerDraft(place: string, dirty: () => boolean, scope: "leave" | "unload" = "leave", onDiscard?: () => void): () => void {
  const draft = { place, dirty, unloadOnly: scope === "unload", onDiscard };
  drafts.add(draft);
  notifyDraftsChanged();
  return () => {
    if (drafts.delete(draft)) notifyDraftsChanged();
  };
}

/** Cancels pending work for drafts the viewer agreed to leave. */
export function discardDrafts(): void {
  for (const draft of drafts) if (!draft.unloadOnly && draft.dirty()) draft.onDiscard?.();
}

/** Calls `watch` when draft places need to be re-checked; returns the unsubscribe. */
export function onDraftsChanged(watch: () => void): () => void {
  watchers.add(watch);
  return () => watchers.delete(watch);
}

/** The places holding unsaved changes a move or a session switch would lose, each named once, in registration order. */
export function unsavedPlaces(): string[] {
  const places = new Set<string>();
  for (const draft of drafts) if (!draft.unloadOnly && draft.dirty()) places.add(draft.place);
  return [...places];
}

/** Whether a reload or closing the tab would lose a draft (any registered one, the page-long ones included). */
export function unsavedOnUnload(): boolean {
  for (const draft of drafts) if (draft.dirty()) return true;
  return false;
}

let prompt: ((leave: Leave) => void) | null = null;

/** Installs the confirmation (App's); returns its removal. */
export function setLeavePrompt(next: (leave: Leave) => void): () => void {
  prompt = next;
  return () => {
    if (prompt === next) prompt = null;
  };
}

/** The one address a confirmed `navigateAnyway` may go to without asking again. */
let passing: string | null = null;
/**
 * Edits seen in every registered editor this tab has mounted: one count that
 * never restarts, so an editor mounted later can't repeat an earlier one's mark.
 */
let edits = 0;

/** Counts one edit in an editor: an input, change or click (`countEdits`), or a change the rich input makes itself (a paste, a drop, undo). */
export function noteEdit(): void {
  edits += 1;
}

/** Counts the edits made in `el` (input, change, click) before its own handlers run; use it as a `ref`. */
export function countEdits(el: HTMLElement): void {
  for (const type of ["input", "change", "click"]) el.addEventListener(type, noteEdit, true);
}

/** Whether a hash change to `to` must not route: unsaved drafts ask first (`proceed` then runs on Discard). */
export function navigationBlocked(to: string, proceed?: () => void, focusOnCancel?: () => void): boolean {
  // A confirmed leave is used up by the next move App routes, wherever it went.
  const confirmed = passing !== null && passing === to;
  passing = null;
  if (confirmed || prompt === null || unsavedPlaces().length === 0) return false;
  prompt({ to, proceed, focusOnCancel });
  return true;
}

/** The tab arrived at `to` with nothing to route (it shows that view already): a confirmed leave for exactly `to` is used up. */
export function arrivedAt(to: string): void {
  if (passing === to) passing = null;
}

/** The edit count, or null with no editor registered (a Discard consent holds only while it is unchanged). */
export function guardMark(): number | null {
  for (const draft of drafts) if (!draft.unloadOnly) return edits;
  return null;
}

let relocator: ((to: string) => void) | null = null;

/** Installs the relocation (App's); returns its removal. */
export function setRelocator(next: (to: string) => void): () => void {
  relocator = next;
  return () => {
    if (relocator === next) relocator = null;
  };
}

/**
 * Shows `to` in place of this entry's address: an open item that moved to
 * another board (phase 17). Unsaved drafts ask first, and the address
 * changes only when the move goes ahead, with `replaceState` (the entry
 * keeps its `{ i }`, no entry is added and no event fires). Never
 * `location.replace`: that leaves the entry with no state, which App takes
 * for a new entry, so a refused move was undone to the wrong entry, again
 * and again with a comment draft open (PR #93 gate).
 */
export function relocate(to: string): void {
  relocator?.(to);
}

/** Goes to `to` past the guard: the viewer confirmed leaving. */
export function navigateAnyway(to: string): void {
  if (location.hash === to) return;
  passing = to;
  setHash(to);
}

/** Redoes a refused Back or Forward (`delta` entries) past the guard: the viewer confirmed leaving for `to`. */
export function traverseAnyway(delta: number, to: string): void {
  passing = to;
  history.go(delta);
}

// Each history entry carries its position in `history.state` (`{ i }`, kept
// with whatever else is there), given when the tab arrives on it, so App can
// undo a refused move by exactly its distance.

/** The position an entry's state records, or null (an entry the tab has not arrived on yet). */
export function historyIndex(state: unknown): number | null {
  const value = typeof state === "object" && state !== null ? (state as { i?: unknown }).i : undefined;
  return typeof value === "number" && Number.isSafeInteger(value) ? value : null;
}

/** `state` (an object, or nothing) with position `index`. */
export function indexedState(state: unknown, index: number): object {
  return { ...(typeof state === "object" && state !== null ? state : {}), i: index };
}
