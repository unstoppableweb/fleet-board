// Quick-open palette (`⌘K` / `Ctrl+K`; docs/design/overlays.md): lists
// loaded cards and daemon title search first, then appends boards and Unified
// once other providers settle. An exact board slug pins first if the highlight
// is still on the first row. Enter opens the highlighted row now (with no row
// it does nothing); Esc closes and returns focus to the opener. Lazy chunk.
import { createEffect, createSignal, on, onCleanup, onMount, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import type { ApiClient } from "../api/client";
import type { ItemCard } from "../api/types";
import { setHash } from "../egress";
import { itemHash } from "../route";
import { MenuList, type MenuItem, type MenuListApi } from "../ui/Menu";
import { uid } from "../ui/ids";
import { SearchIcon } from "../ui/icons";
import { StatusGlyph } from "../ui/StatusGlyph";
import { boardMark } from "../views/BoardMark";
import { useBoardInventory } from "../views/BoardPicker";
import { HEX, type BoardCtx } from "../views/context";
import { prepare } from "./fuzzy";
import { boards, loadedCards, PROVIDER_LIMIT, titleSearch, type KnownCard, type PaletteItemDetail, type PaletteKit, type PaletteProvider, type PaletteResult } from "./providers";
import { redactText } from "../safeLinks";
import "../ui/field.css";
import "../ui/form-field.css";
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
    return [...group].sort((a, b) => Number(b.pinFirst === true) - Number(a.pinFirst === true) || b.score - a.score);
  });
}

function ItemDetail(p: PaletteItemDetail & { appearance: () => Parameters<typeof boardMark>[0] }): JSX.Element {
  const board = () => p.appearance() ? redactText(p.slug) : "";
  return (
    <span class="palette-item-detail">
      <span class="card-ref entity-label" title={`${board()}#${p.number}`}>
        {boardMark(p.appearance())}<span><span class="ref-slug">{board()}</span><span class="ref-num">#{p.number}</span></span>
      </span>
      {p.status && <span class="palette-status">{redactText(p.status)}</span>}
    </span>
  );
}

export function BoardPalette(props: {
  client: ApiClient;
  ctx: BoardCtx;
  slug: () => string;
  labelName: KnownCard["labelName"];
  categoryNames: Readonly<Record<string, string>>;
  openItem: (number: number) => void;
  onClose: () => void;
}): JSX.Element {
  const { store, kind, boardSlug } = props.ctx;
  const providers = (kit: PaletteKit): PaletteProvider[] => {
    const describe = (card: ItemCard, slug: string) => ({
      status: card.board_id === store.board()?.id ? store.status(card.status_id) : undefined,
      fallbackStatus: props.categoryNames[card.status_category ?? ""],
      open: () => {
        if (card.board_id === store.board()?.id) props.openItem(card.number);
        else setHash(itemHash(card.board_id, kind, card.number));
      },
    });
    const known = function* (): Iterable<KnownCard> {
      for (const status of store.statuses()) {
        for (const id of store.heldIds(status.id)) {
          const card = store.card(id);
          if (card === undefined) continue;
          const slug = props.slug();
          yield { card, slug, labelName: props.labelName, ...describe(card, slug) };
        }
      }
    };
    const server = kit.titleSearch("daemon", props.client, { kind, preferBoard: () => store.board()?.id, slugOf: boardSlug, describe });
    const local = kit.loadedCards("board", known, kind);
    const places = kit.boards("boards", props.client);
    return server === null ? [local, places] : [local, server, places];
  };
  return <Palette providers={providers} placeholder={kind === "project" ? "Find a project or board" : "Find a task or board"} onClose={props.onClose} />;
}

export function Palette(props: PaletteProps): JSX.Element {
  const id = uid("palette");
  const board = useBoardInventory();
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
    titleSearch: (id, client, options) => titleSearch(id, client, options, life.signal),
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

  const atFirst = (): boolean => {
    const first = rows()[0];
    if (first === undefined) return true;
    const list = api();
    const active = list?.activeId();
    return active === undefined || active === `${list?.listId}-${encodeURIComponent(first.id)}`;
  };
  const publish = (groups: ReadonlyArray<readonly PaletteResult[]>, allowPin: boolean, keepPin = false): void => {
    const arranged = arrange(groups);
    const next: MenuItem[] = [];
    const push = (result: PaletteResult, group: string, groupLabel?: string): void => {
      results.set(result.id, result);
      // Titles are agent-written: shown with no sign-in token. The matched
      // spans index the title as written, so a redacted one shows none.
      const label = redactText(result.label);
      const detail = result.detail;
      const count = typeof detail === "string" ? redactText(detail) : detail && <ItemDetail {...detail} appearance={() => board().get(detail.boardId)} />;
      const icon = result.id.startsWith("board:") ? () => boardMark(board().get(result.id.slice(6))) : typeof detail === "object" && detail.status
        ? () => <StatusGlyph category={detail.category} color={detail.color && HEX.test(detail.color) ? detail.color : undefined} />
        : undefined;
      next.push({ id: result.id, label, spans: label === result.label ? result.spans : undefined, icon, count, group, groupLabel, title: label, testid: "palette-result" });
    };
    let promoted: string | undefined;
    const first = keepPin ? rows()[0] : undefined;
    const pinned = first?.group === "pinned" ? first.id : undefined;
    if (allowPin || pinned !== undefined) {
      let hasEarlier = false;
      for (let index = 0; index < arranged.length; index += 1) {
        const group = arranged[index] ?? [];
        const hit = group.find((result) => pinned === undefined ? result.pinFirst === true : result.id === pinned);
        if (hit !== undefined) {
          if (hasEarlier) {
            promoted = hit.id;
            push(hit, "pinned", providers[index]?.label);
          }
          break;
        }
        if (group.length > 0) hasEarlier = true;
      }
    }
    arranged.forEach((group, index) => {
      const groupLabel = providers[index]?.label;
      for (const result of group) {
        if (result.id === promoted) continue;
        push(result, String(index), groupLabel);
      }
    });
    setRows(next);
    if (allowPin && promoted !== undefined) api()?.first();
  };
  // Each query: synchronous and debounced primary providers run first; trailing
  // providers (boards and Unified) join once every other provider has settled.
  // A failing provider leaves the others' rows.
  let generation = 0;
  onCleanup(() => {
    generation += 1;
  });
  createEffect(
    on(query, (q) => {
      generation += 1;
      const mine = generation;
      if (prepare(q) === null) {
        setPending(0);
        setRows([]);
        return;
      }
      // A newer query (or closing) aborts this one's requests.
      const abort = new AbortController();
      onCleanup(() => abort.abort());
      const groups: PaletteResult[][] = providers.map(() => []);
      const debounced: Array<{ index: number; provider: PaletteProvider }> = [];
      const trailing: Array<{ index: number; provider: PaletteProvider }> = [];
      let primaryLeft = 0;
      const ask = (index: number, provider: PaletteProvider, onDone: () => void): boolean => {
        try {
          let updated = false;
          const answer = provider.search(q, abort.signal, (next) => {
            if (mine !== generation || abort.signal.aborted) return;
            updated = true;
            groups[index] = next;
            publish(groups, false, true);
          });
          if (answer instanceof Promise) {
            answer
              .then((list) => {
                if (mine === generation && !updated) groups[index] = [...list];
              }, () => undefined)
              .finally(() => {
                if (mine === generation) onDone();
              });
            return true;
          }
          if (!updated) groups[index] = [...answer];
        } catch {
          groups[index] = [];
        }
        return false;
      };
      const runTrailing = (): void => {
        let left = 0;
        for (const { index, provider } of trailing) {
          if (
            ask(index, provider, () => {
              setPending((n) => Math.max(0, n - 1));
              if ((left -= 1) === 0) publish(groups, atFirst());
            })
          ) left += 1;
          else setPending((n) => Math.max(0, n - 1));
        }
        if (left === 0) publish(groups, atFirst());
      };
      const donePrimary = (): void => {
        publish(groups, false);
        setPending((n) => Math.max(0, n - 1));
        if ((primaryLeft -= 1) === 0 && trailing.length > 0) runTrailing();
      };
      providers.forEach((provider, index) => {
        if (provider.afterSettled === true) trailing.push({ index, provider });
        else if ((provider.debounceMs ?? 0) > 0) debounced.push({ index, provider });
        else if (ask(index, provider, donePrimary)) primaryLeft += 1;
      });
      primaryLeft += debounced.length;
      publish(groups, false);
      setPending(primaryLeft + trailing.length);
      if (primaryLeft === 0) {
        if (trailing.length > 0) runTrailing();
        return;
      }
      if (debounced.length > 0) {
        const timer = setTimeout(() => {
          for (const { index, provider } of debounced) {
            if (!ask(index, provider, donePrimary)) donePrimary();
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
        api()?.move(e.key === "ArrowDown" ? 1 : -1);
        break;
      case "Home":
        api()?.first();
        break;
      case "End":
        api()?.last();
        break;
      case "Enter":
        // Enter opens the highlighted row now; with no row it does nothing.
        api()?.pick();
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
        <div class="palette-list">
          {/* The palette's own rows: already matched and ranked, so the list does no filtering. */}
          <MenuList
            items={rows()}
            label="Results"
            mode="listbox"
            maxItems={providers.length * PROVIDER_LIMIT}
            emptyText={emptyText()}
            footer={pending() > 0 && rows().length > 0 ? () => <span data-testid="palette-searching">Searching…</span> : undefined}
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
