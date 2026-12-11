// The quick-open palette (docs/design/overlays.md, "Command
// palette"): a Combobox in a modal dialog on the spotlight layer, opened with
// ⌘K / Ctrl+K. It asks every provider (`providers.ts`) for results as the user
// types and lists them in groups, in the providers' order, each best first:
// the view's loaded cards (fuzzy), then the daemon's title search for cards
// not loaded yet. Arrows, Home and End move the current row while focus stays
// in the field; Enter or a click runs it (opening the item); Esc closes the
// palette and focus returns to what opened it. A provider that fails leaves
// the others' results; a later command-palette change adds providers of commands and places. Lazy:
// only its shortcut is in the first load.
import { createEffect, createSignal, on, onCleanup, onMount, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import { MenuList, type MenuItem, type MenuListApi } from "../ui/Menu";
import { uid } from "../ui/ids";
import { SearchIcon } from "../ui/icons";
import { prepare } from "./fuzzy";
import { boards, loadedCards, PROVIDER_LIMIT, titleSearch, type PaletteKit, type PaletteProvider, type PaletteResult } from "./providers";
import { redactText } from "../safeLinks";
import "../ui/field.css";
import "../ui/dialog.css";
import "./palette.css";

export interface PaletteProps {
  /**
   * The providers, in order, built with the kit this chunk brings (so the views
   * load none of it until the palette opens); a later command-palette change adds its own.
   */
  providers: (kit: PaletteKit) => readonly PaletteProvider[];
  /** The field's placeholder (Find a task). */
  placeholder: string;
  onClose: () => void;
}

/** One row per id across groups, in the providers' order; each group best first. */
export function arrange(groups: ReadonlyArray<readonly PaletteResult[]>): PaletteResult[][] {
  const seen = new Set<string>();
  return groups.map((results) => {
    const group = results.filter((result) => !seen.has(result.id));
    for (const result of group) seen.add(result.id);
    return [...group].sort((a, b) => b.score - a.score);
  });
}

export function Palette(props: PaletteProps): JSX.Element {
  const id = uid("palette");
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
  const [query, setQuery] = createSignal("");
  const [rows, setRows] = createSignal<MenuItem[]>([]);
  /** Providers still answering the current query (the daemon's title search). */
  const [pending, setPending] = createSignal(0);
  const [api, setApi] = createSignal<MenuListApi | undefined>(undefined);
  const life = new AbortController();
  onCleanup(() => life.abort());
  const providers = props.providers({
    loadedCards,
    titleSearch,
    boards: (providerId, client, signal) => boards(providerId, client, signal ?? life.signal),
  });
  /**
   * What each row runs, by id. Kept across queries (an id is one item, whichever
   * answer named it), so a late answer for an older query can't strand a row.
   */
  const results = new Map<string, PaletteResult>();
  let field: HTMLInputElement | undefined;
  let box: HTMLDivElement | undefined;
  onMount(() => field?.focus());
  onCleanup(() => opener?.focus());
  // Focus stays in the field: anything that lands outside the palette comes back.
  const onFocusIn = (e: FocusEvent): void => {
    if (box !== undefined && e.target instanceof Node && !box.contains(e.target)) field?.focus();
  };
  document.addEventListener("focusin", onFocusIn);
  onCleanup(() => document.removeEventListener("focusin", onFocusIn));

  let navigated = false;
  let pendingEnter = false;
  let immediatePending = 0;
  let firstId: string | undefined;
  const publish = (groups: ReadonlyArray<readonly PaletteResult[]>): void => {
    const next: MenuItem[] = [];
    arrange(groups).forEach((group, index) => {
      const groupLabel = providers[index]?.label;
      for (const result of group) {
        results.set(result.id, result);
        // Titles are agent-written: shown with no sign-in token. The matched
        // spans index the title as written, so a redacted one shows none.
        const label = redactText(result.label);
        next.push({ id: result.id, label, spans: label === result.label ? result.spans : undefined, count: result.detail === undefined ? undefined : redactText(result.detail), group: String(index), groupLabel, title: label, testid: "palette-result" });
      }
    });
    const nextFirst = next[0]?.id;
    const headChanged = nextFirst !== firstId;
    firstId = nextFirst;
    setRows(next);
    if (!navigated && headChanged && nextFirst !== undefined) api()?.first();
  };
  // Each query: synchronous providers answer at once; non-debounced async
  // providers (the board list on first open) settle immediately; debounced
  // providers (the daemon title search) wait for the pause. A failing provider
  // leaves the others' rows.
  let generation = 0;
  onCleanup(() => {
    generation += 1;
    pendingEnter = false;
  });
  createEffect(
    on(query, (q) => {
      generation += 1;
      const mine = generation;
      navigated = false;
      pendingEnter = false;
      immediatePending = 0;
      firstId = undefined;
      if (prepare(q) === null) {
        setPending(0);
        setRows([]);
        return;
      }
      const groups: PaletteResult[][] = providers.map(() => []);
      const immediate: Array<{ index: number; answer: Promise<readonly PaletteResult[]> }> = [];
      const debounced: Array<{ index: number; provider: PaletteProvider }> = [];
      providers.forEach((provider, index) => {
        if ((provider.debounceMs ?? 0) > 0) {
          debounced.push({ index, provider });
          return;
        }
        try {
          const answer = provider.search(q);
          if (answer instanceof Promise) immediate.push({ index, answer });
          else groups[index] = [...answer];
        } catch {
          groups[index] = [];
        }
      });
      publish(groups);
      immediatePending = immediate.length;
      setPending(immediate.length + debounced.length);
      if (immediate.length === 0 && debounced.length === 0) return;
      // A newer query (or closing) aborts this one's requests.
      const abort = new AbortController();
      onCleanup(() => abort.abort());
      const settle = (index: number, promise: Promise<readonly PaletteResult[]>, waitEnter: boolean): void => {
        promise
          .then(
            (answer) => {
              if (mine !== generation) return;
              groups[index] = [...answer];
              publish(groups);
            },
            () => undefined,
          )
          .finally(() => {
            if (mine !== generation) return;
            setPending((n) => Math.max(0, n - 1));
            if (waitEnter) {
              immediatePending = Math.max(0, immediatePending - 1);
              if (immediatePending === 0 && pendingEnter) {
                pendingEnter = false;
                api()?.pick();
              }
            }
          });
      };
      for (const { index, answer } of immediate) settle(index, answer, true);
      if (debounced.length > 0) {
        const timer = setTimeout(() => {
          for (const { index, provider } of debounced) {
            settle(
              index,
              Promise.resolve().then(() => provider.search(q, abort.signal)),
              false,
            );
          }
        }, Math.max(0, ...debounced.map(({ provider }) => provider.debounceMs ?? 0)));
        onCleanup(() => clearTimeout(timer));
      }
    }),
  );
  const run = (item: MenuItem): void => {
    const result = results.get(item.id);
    props.onClose();
    result?.run();
  };
  const onKeyDown = (e: KeyboardEvent): void => {
    if (e.isComposing) return;
    switch (e.key) {
      case "ArrowDown":
      case "ArrowUp":
        navigated = true;
        pendingEnter = false;
        api()?.move(e.key === "ArrowDown" ? 1 : -1);
        break;
      case "Home":
        navigated = true;
        pendingEnter = false;
        api()?.first();
        break;
      case "End":
        navigated = true;
        pendingEnter = false;
        api()?.last();
        break;
      case "Enter":
        if (immediatePending > 0 && !navigated) pendingEnter = true;
        else api()?.pick();
        break;
      case "Escape":
        props.onClose();
        break;
      case "Tab":
        // The field is the palette's only stop.
        break;
      default:
        return;
    }
    e.preventDefault();
    e.stopPropagation();
  };
  const emptyText = (): string => (query().trim() === "" ? "Type a task, board, number (#12) or label" : pending() > 0 ? "Searching…" : "No matches");
  return (
    <Portal>
      <div class="ui-scrim palette-scrim" onPointerDown={(e) => {
        e.preventDefault();
        props.onClose();
      }} />
      <div ref={box} class="palette" role="dialog" aria-modal="true" aria-label="Quick open" data-testid="palette">
        <div class="palette-field">
          <span class="palette-glyph" aria-hidden="true">
            <SearchIcon />
          </span>
          <label class="ui-visually-hidden" for={id}>
            Quick open
          </label>
          <input
            ref={field}
            id={id}
            class="ui-input palette-input"
            data-size="md"
            data-testid="palette-input"
            type="text"
            role="combobox"
            autocomplete="off"
            spellcheck={false}
            maxLength={256}
            aria-autocomplete="list"
            aria-expanded="true"
            aria-controls={api()?.listId}
            aria-activedescendant={api()?.activeId()}
            aria-busy={pending() > 0 ? true : undefined}
            placeholder={props.placeholder}
            value={query()}
            onInput={(e) => setQuery(e.currentTarget.value)}
            onKeyDown={onKeyDown}
          />
        </div>
        <div
          class="palette-list"
          onMouseMove={(e) => {
            if (e.target instanceof Element && e.target.closest(".ui-menu-row") !== null) {
              navigated = true;
              pendingEnter = false;
            }
          }}
        >
          {/* The palette's own rows: already matched and ranked, so the list does no filtering. */}
          <MenuList
            items={rows()}
            label="Results"
            mode="listbox"
            maxItems={providers.length * PROVIDER_LIMIT}
            emptyText={emptyText()}
            footer={pending() > 0 && rows().length > 0 ? () => <span data-testid="palette-searching">Searching other tasks…</span> : undefined}
            api={(next) => setApi(() => next)}
            onSelect={run}
            onClose={() => props.onClose()}
            testid="palette-list"
          />
        </div>
      </div>
    </Portal>
  );
}

export default Palette;
