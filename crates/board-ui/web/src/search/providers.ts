// The quick-open palette's providers (docs/design/overlays.md,
// "Command palette"): the palette is a shell that asks a list of providers
// for results and shows them in groups, in the providers' order. The board and
// unified views give it their loaded cards (fuzzy, on the client) and the
// daemon's title search for cards not loaded yet; a later command-palette change adds providers of
// commands and places. This module is the shell's contract and the card
// providers' helpers; the palette itself (`Palette.tsx`) is a lazy chunk.
import { anySignal, errorCode, type ApiClient } from "../api/client";
import type { ItemCard, ItemKind, PageToken, Status, StatusCategory } from "../api/types";
import { reloadOnAccessEnd } from "../accessEnd";
import { hasTitleSearch } from "../features";
import { setHash } from "../egress";
import { boardHash, parseRoute, UNIFIED_HASH } from "../route";
import { redactText } from "../safeLinks";
import { cardText, matchCard } from "./cards";
import { fuzzy, matchPrepared, prepare, type FuzzyQuery, type Span } from "./fuzzy";

/** One row of the palette. */
export interface PaletteResult {
  /** Unique across providers; the first provider to give an id keeps it (a loaded card over the daemon's copy). */
  id: string;
  label: string;
  /** The label's matched spans, highlighted. */
  spans?: Span[];
  detail?: string | PaletteItemDetail;
  /** Higher first within the provider's group. */
  score: number;
  /** Promotes this row to the top while the highlight has not moved (exact board slug). */
  pinFirst?: boolean;
  /** What Enter or a click does; the palette closes first. */
  run: () => void;
}

export interface PaletteItemDetail {
  boardId: string;
  slug: string;
  number: number;
  status: string;
  category: StatusCategory | "duplicate";
  color?: string;
}

export interface PaletteProvider {
  id: string;
  /** Optional group heading shown above this provider's rows (for example, "Boards"). */
  label?: string;
  /**
   * Asked with the query (never blank); a promise for the daemon's answers.
   * The signal aborts when the query changes or the palette closes.
   * A provider can publish revised metadata after its first answer.
   */
  search: (query: string, signal?: AbortSignal, update?: (rows: PaletteResult[]) => void) => readonly PaletteResult[] | Promise<readonly PaletteResult[]>;
  /**
   * Asked only once the user pauses this long (a request to the daemon); the
   * others answer at once, and this group joins the list when it answers.
   */
  debounceMs?: number;
  /** Runs after every other provider has settled, joining the list once. */
  afterSettled?: boolean;
}

/** The helpers the palette's chunk hands the views to build their providers. */
export interface PaletteKit {
  loadedCards: typeof loadedCards;
  titleSearch: typeof titleSearch;
  boards: typeof boards;
}

/** Most results one card provider gives. */
export const PROVIDER_LIMIT = 30;

/**
 * Most `find_items` pages one title search reads: the daemon scans a bounded
 * number of rows per page and may answer a short page with `next`, so a match
 * past the first scan needs the next page.
 */
export const TITLE_SEARCH_PAGES = 5;

interface CardDescription {
  status?: Status;
  fallbackStatus?: string;
  open: () => void;
}

/** A card the views know, with what the palette shows for it. */
export interface KnownCard extends CardDescription {
  card: ItemCard;
  /** The card's board's slug, and its label names, for matching. */
  slug: string;
  labelName: (id: string) => string | undefined;
}

function currentStatus(card: ItemCard, status?: Status): Status | undefined {
  return status !== undefined && (card.status_category === undefined || status.category === card.status_category) ? status : undefined;
}

function itemDetail(card: ItemCard, slug: string, status: Status | undefined, fallbackStatus?: string): PaletteItemDetail {
  status = currentStatus(card, status);
  return {
    slug, boardId: card.board_id,
    number: card.number,
    status: status?.name ?? fallbackStatus ?? "",
    category: status?.role === "duplicate" ? "duplicate" : status?.category ?? card.status_category ?? "unknown",
    color: status?.color,
  };
}

/** Matches a prepared query against a board's redacted name and slug. */
export function matchBoard(query: FuzzyQuery, name: string, slug?: string): { score: number; spans: Span[] } | null {
  const byName = matchPrepared(query, name);
  const bySlug = slug === undefined ? null : matchPrepared(query, slug);
  if (byName === null && bySlug === null) return null;
  return { score: Math.max(byName?.score ?? -Infinity, bySlug?.score ?? -Infinity), spans: byName?.spans ?? [] };
}

const BOARD_LIST_PAGES = 20;

type BoardEntry = { id: string; slug: string; name: string };

async function fetchBoardEntries(client: Pick<ApiClient, "rpc">, signal?: AbortSignal): Promise<BoardEntry[]> {
  const entries: BoardEntry[] = [];
  let after: PageToken | undefined;
  for (let page = 0; page < BOARD_LIST_PAGES; page += 1) {
    signal?.throwIfAborted();
    const result = await client.rpc("list_boards", { limit: 500, after }, signal);
    for (const { id, slug, name } of result.items) entries.push({ id, slug, name });
    if (!result.next) break;
    after = result.next;
  }
  signal?.throwIfAborted();
  return entries;
}

/**
 * Boards returned by `list_boards`, plus Unified (`#/unified`), matched fuzzily
 * by name and slug. Loaded once when first needed and cached on success for the
 * palette's life.
 */
export function boards(id: string, client: Pick<ApiClient, "rpc">, signal?: AbortSignal): PaletteProvider {
  let cached: readonly BoardEntry[] | undefined;
  let ready: Promise<readonly BoardEntry[] | null> | undefined;
  const load = (): Promise<readonly BoardEntry[] | null> => {
    if (ready !== undefined) return ready;
    const pending = fetchBoardEntries(client, signal).then(
      (list) => (cached = list),
      () => {
        if (ready === pending) ready = undefined;
        return null;
      },
    );
    ready = pending;
    return pending;
  };
  const match = (query: string, list: readonly BoardEntry[] | null): PaletteResult[] => {
    const prepared = prepare(query);
    if (prepared === null) return [];
    const results: PaletteResult[] = [];
    if (list !== null) {
      const exactSlug = query.trim().toLowerCase();
      for (const board of list) {
        const name = redactText(board.name);
        const found = matchBoard(prepared, name, board.slug);
        if (found === null) continue;
        const exact = board.slug.toLowerCase() === exactSlug;
        results.push({
          id: `board:${board.id}`,
          label: name,
          spans: found.spans,
          detail: name === board.slug ? "Board" : `Board · ${board.slug}`,
          score: found.score,
          ...(exact ? { pinFirst: true } : {}),
          run: () => setHash(boardHash(typeof location !== "undefined" && board.slug && parseRoute(location.hash)?.slug === board.slug ? board.slug : board.id, "task")),
        });
      }
    }
    results.sort((a, b) => Number(b.pinFirst === true) - Number(a.pinFirst === true) || b.score - a.score);
    const unified = matchBoard(prepared, "Unified");
    if (unified === null) return results.slice(0, PROVIDER_LIMIT);
    return [
      ...results.slice(0, PROVIDER_LIMIT - 1),
      { id: "board:unified", label: "Unified", spans: unified.spans, detail: "View · All boards", score: -1, run: () => setHash(UNIFIED_HASH) },
    ];
  };
  let latest = 0;
  return {
    id,
    label: "Boards",
    afterSettled: true,
    search: (query, querySignal) => {
      latest += 1;
      const mine = latest;
      if (cached !== undefined) return match(query, cached);
      return load().then((list) => (mine !== latest || querySignal?.aborted === true ? [] : match(query, list)));
    },
  };
}

/** The loaded cards' provider: fuzzy on the client, best first. */
export function loadedCards(id: string, cards: () => Iterable<KnownCard>, kind?: ItemKind): PaletteProvider {
  return {
    id,
    label: kind === "project" ? "Projects" : "Tasks",
    search: (query) => {
      const prepared = prepare(query);
      if (prepared === null) return [];
      const results: PaletteResult[] = [];
      for (const known of cards()) {
        const found = matchCard(prepared, cardText(known.card, known.slug, known.labelName));
        if (found === null) continue;
        results.push({ id: known.card.id, label: known.card.title, spans: found.titleSpans, detail: itemDetail(known.card, known.slug, known.status, known.fallbackStatus), score: found.score, run: known.open });
      }
      results.sort((a, b) => b.score - a.score);
      return results.slice(0, PROVIDER_LIMIT);
    },
  };
}

/** Bound the query's wait and leave the shared lookup running. */
function waitForBoard<T>(pending: Promise<T>, signal?: AbortSignal): Promise<T | undefined> {
  return new Promise((resolve) => {
    const finish = (value?: T) => {
      clearTimeout(timer);
      signal?.removeEventListener("abort", stop);
      resolve(value);
    };
    const stop = () => finish();
    const timer = setTimeout(stop, 150);
    if (signal?.aborted) stop();
    else signal?.addEventListener("abort", stop, { once: true });
    void pending.then(finish, stop);
  });
}

const MAX_CONCURRENT_BOARD_READS = 3;
const CATALOG_TTL_MS = 15_000;
type BoardCatalog = { slug: string; statuses: Status[]; fetchedAt: number };
type BoardRead = {
  info?: BoardCatalog;
  previous?: BoardCatalog;
  promise: Promise<BoardCatalog | undefined>;
  join: (signal?: AbortSignal) => void;
};

/**
 * The daemon's title search (`find_items { title }`, manifest feature
 * `item.title_search`) for cards not loaded yet: a case-insensitive substring
 * of the title, the preferred board's first. Null when the daemon lacks it.
 */
export function titleSearch(
  id: string,
  client: Pick<ApiClient, "manifest" | "rpc">,
  options: {
    kind: ItemKind;
    /** The loaded board in a single-board view. */
    preferBoard?: () => string | undefined;
    /** A slug from the view. In a single-board view, only ask for its own slug. */
    slugOf: (board: string) => string | undefined;
    describe: (card: ItemCard, slug: string) => CardDescription;
  },
  sessionSignal?: AbortSignal,
): PaletteProvider | null {
  if (!hasTitleSearch(client.manifest)) return null;
  const catalog = options.kind === "project" ? "project_statuses" : "task_statuses";
  // A board shares one queued or active read across all queries that need it.
  const read = new Map<string, BoardRead>();
  const knownSlugs = new Map<string, string>();
  const queued = new Set<() => Promise<void>>();
  let running = 0;
  const pump = () => {
    for (const start of queued) {
      if (running >= MAX_CONCURRENT_BOARD_READS || sessionSignal?.aborted) break;
      queued.delete(start);
      void start();
    }
  };
  const boardInfo = (board: string, signal?: AbortSignal, previous?: BoardCatalog): BoardRead => {
    const existing = read.get(board);
    if (existing !== undefined) {
      if (existing.info === undefined) existing.join(signal);
      return existing;
    }
    const transport = new AbortController();
    const waiters = new Set<AbortSignal | undefined>();
    let resolve!: (info?: BoardCatalog) => void;
    const entry: BoardRead = {
      previous,
      promise: new Promise((done) => { resolve = done; }),
      join: (query) => {
        if (waiters.has(query)) return;
        waiters.add(query);
        query?.addEventListener("abort", leave, { once: true });
      },
    };
    const leave = (event: Event) => {
      waiters.delete(event.target as AbortSignal);
      if (waiters.size === 0) cancel();
    };
    const finish = (info?: BoardCatalog) => {
      sessionSignal?.removeEventListener("abort", cancel);
      for (const query of waiters) query?.removeEventListener("abort", leave);
      waiters.clear();
      entry.info = info;
      entry.previous = undefined;
      if (info !== undefined) knownSlugs.set(board, info.slug);
      else if (read.get(board) === entry) read.delete(board);
      resolve(info);
    };
    const cancel = () => {
      queued.delete(start);
      finish();
      transport.abort();
    };
    const start = async () => {
      running += 1;
      let info: BoardCatalog | undefined;
      try {
        const result = await client.rpc("get_board", { board }, transport.signal);
        info = { slug: result.board.slug, statuses: result[catalog], fetchedAt: Date.now() };
      } catch (error) {
        if (!transport.signal.aborted && ["not_found", "forbidden"].includes(errorCode(error) ?? "")) reloadOnAccessEnd(client.rpc);
        // Drop the failed lookup so a later query can retry.
      }
      if (!transport.signal.aborted) finish(info);
      running -= 1;
      pump();
    };
    read.set(board, entry);
    entry.join(signal);
    sessionSignal?.addEventListener("abort", cancel, { once: true });
    queued.add(start);
    pump();
    return entry;
  };
  const catalogStatus = (card: ItemCard, info?: BoardCatalog) =>
    currentStatus(card, info?.statuses?.find((status) => status.id === card.status_id));
  return {
    id,
    label: options.kind === "project" ? "Other projects" : "Other tasks",
    debounceMs: 150,
    search: async (query, signal, update) => {
      const title = query.trim().slice(0, 256);
      if (title === "") return [];
      const board = options.preferBoard?.();
      const items: ItemCard[] = [];
      let after: PageToken | undefined;
      for (let pages = 0; pages < TITLE_SEARCH_PAGES && items.length < PROVIDER_LIMIT; pages += 1) {
        const page = await client.rpc(
          "find_items",
          { title, kind: options.kind, ...(board === undefined ? {} : { prefer_board: board }), limit: PROVIDER_LIMIT - items.length, ...(after === undefined ? {} : { after }) },
          anySignal(signal, sessionSignal),
        );
        items.push(...page.items);
        if (page.next === undefined) break;
        after = page.next;
      }
      signal?.throwIfAborted();
      sessionSignal?.throwIfAborted();
      const now = Date.now();
      const refreshes = new Map<string, BoardRead>();
      const late = new Map<BoardRead, Array<(rows: PaletteResult[], info: BoardCatalog) => void>>();
      const rows = await Promise.all(items.map(async (card, index) => {
        const boardId = card.board_id;
        const knownSlug = options.preferBoard === undefined || boardId === board ? options.slugOf(boardId) : undefined;
        const known = knownSlug === undefined ? undefined : options.describe(card, knownSlug);
        let asked = currentStatus(card, known?.status) === undefined ? boardInfo(boardId, signal) : undefined;
        const settled = asked?.info;
        if (settled !== undefined && (now - settled.fetchedAt >= CATALOG_TTL_MS || catalogStatus(card, settled) === undefined)) {
          if (read.get(boardId) === asked) read.delete(boardId);
          asked = refreshes.get(boardId) ?? boardInfo(boardId, signal, settled);
          refreshes.set(boardId, asked);
        }
        const previous = asked?.previous;
        const info = asked?.info ?? (asked === undefined ? undefined : await waitForBoard(asked.promise, signal));
        signal?.throwIfAborted();
        sessionSignal?.throwIfAborted();
        // The daemon matched a substring; the fuzzy matcher finds it for the highlight.
        const spans = fuzzy(query, card.title)?.spans ?? [];
        const row = (resolved?: BoardCatalog): PaletteResult => {
          const slug = knownSlug ?? resolved?.slug ?? previous?.slug ?? knownSlugs.get(boardId) ?? boardId;
          const { status, fallbackStatus, open } = known ?? options.describe(card, slug);
          const cached = catalogStatus(card, resolved ?? previous);
          if (resolved !== undefined && cached === undefined && read.get(boardId) === asked) read.delete(boardId);
          return { id: card.id, label: card.title, spans, detail: itemDetail(card, slug, currentStatus(card, status) ?? cached, fallbackStatus), score: items.length - index, run: open };
        };
        if (info === undefined && asked !== undefined && update !== undefined) {
          const revise = late.get(asked) ?? [];
          revise.push((current, resolved) => { current[index] = row(resolved); });
          late.set(asked, revise);
        }
        return row(info);
      }));
      const current = [...rows];
      for (const [entry, revisions] of late) {
        void entry.promise.then((info) => {
          if (info === undefined || signal?.aborted || sessionSignal?.aborted) return;
          for (const revise of revisions) revise(current, info);
          update?.([...current]);
        });
      }
      return rows;
    },
  };
}
