// The omni-search's state in a view (docs/design/search.md),
// shared by the board and unified views: the query and its `?q=` in the
// address, the lazy fuzzy filter (`filter.ts`, loaded on the first query) and
// its load-failure notice. Only this wiring is in the first load; the matcher
// and the palette are lazy chunks.
import { createEffect, createMemo, createSignal, on, onCleanup, Show, untrack, type Accessor, type JSX } from "solid-js";
import { withStyles } from "../lazyStyles";
import { hashQuery, withQuery } from "../route";
import { Button } from "../ui/Button";
import type { CardFilter } from "./filter";
import { replaceAddress } from "../egress";

/** A modal dialog (an attachment preview, a confirmation) is open: quick open waits, so Esc stays the dialog's. */
export const modalOpen = (): boolean => document.querySelector('[aria-modal="true"]') !== null;

/** Replaces the address's hash in place (no history entry), keeping App's history state. */
const replaceHash = (hash: string): void => {
  if (location.hash !== hash) replaceAddress(history.state, location.search + hash);
};

export interface ViewSearch {
  query: Accessor<string>;
  setQuery: (query: string) => void;
  /** The query's card filter; null while blank or until the matcher's chunk arrives (the query hides nothing meanwhile). */
  queryFilter: Accessor<CardFilter | null>;
  /** "Search didn't load." with Retry, while the matcher's chunk has failed. */
  notice: () => JSX.Element;
}

/**
 * The view's search, kept in the address as `?q=`: typing rewrites it in
 * place (an over-long one is respelled capped on opening). An address that
 * names a search (Back, Forward, one edited by hand) brings it; one without
 * (a link to another item, `?q=` deleted by hand) gets the current search
 * back. `paused` (the settings page, a deleted board) leaves the address be.
 * The view's own route effects carry the search through their rewrites.
 */
export function createViewSearch(paused: () => boolean = () => false): ViewSearch {
  const [query, setQuery] = createSignal(hashQuery(location.hash));
  const [kit, setKit] = createSignal<typeof import("./filter") | null>(null);
  const [failed, setFailed] = createSignal(false);
  const load = (): void => {
    setFailed(false);
    withStyles(() => import("./filter")).then(
      (loaded) => setKit(() => loaded),
      () => setFailed(true),
    );
  };
  createEffect(() => {
    if (query().trim() !== "" && kit() === null && !failed()) untrack(load);
  });
  const queryFilter = createMemo(() => (query().trim() === "" ? null : (kit()?.cardFilter(query()) ?? null)));
  createEffect(
    on(query, (q) => {
      if (!paused()) replaceHash(withQuery(location.hash, q));
    }),
  );
  const onHash = (): void => {
    if (!location.hash.includes("?")) {
      if (!paused()) replaceHash(withQuery(location.hash, query()));
      return;
    }
    const q = hashQuery(location.hash);
    if (q !== query()) setQuery(q);
    // The address keeps the search as the view holds it (capped, one spelling).
    replaceHash(withQuery(location.hash, q));
  };
  window.addEventListener("hashchange", onHash);
  onCleanup(() => window.removeEventListener("hashchange", onHash));
  const notice = (): JSX.Element => (
    <Show when={failed()}>
      <span class="search-failed" role="alert" data-testid="search-failed">
        Search didn't load.{" "}
        <Button variant="ghost" size="sm" testid="search-retry" onClick={load}>
          Retry
        </Button>
      </span>
    </Show>
  );
  return { query, setQuery, queryFilter, notice };
}
