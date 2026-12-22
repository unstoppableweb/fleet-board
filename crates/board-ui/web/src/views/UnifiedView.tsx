// The unified view (`#/unified`, owner request): every board's tasks that the
// viewer can read (every board `list_boards` returns) in six status-category
// columns, for viewing across boards. A lazy chunk (`lazyPanel` in `App.tsx`):
// only the switcher's entry is in the first load.
//
// Each board keeps its own BoardController and store, loaded with the board
// view's `get_board_view`, so reconciliation and caps are the board view's;
// `store/unified.ts` merges them. With the manifest feature
// `board.unified_column` each column pages the daemon's cross-board order
// (`get_unified_column`), hands each page's cards to their boards' stores,
// and shows every held card up to the last one loaded, so the order is exact
// (live events keep the held cards current). A board reload, a re-ranked
// column, a renamed board or another Board filter reloads the pages. An
// older daemon falls back to each board paging its own statuses. One
// event stream carries every board (the SSE route takes several `board`
// parameters; one stream per board would exhaust the browser's connections),
// which restarts as each board loads and resumes from its own position (or
// from an older snapshot cursor of a board that loaded since it opened); each
// controller drops what it already has.
//
// A card dragged to another category moves to its own board's first status
// in that category (`move_item`, at the bottom), so the board's move policy
// and preconditions apply as on the board; a board without such a status
// refuses the drop, and its column shows as not droppable while dragging.
// There is no reordering within a column (rank is per board). Opening a card
// shows its normal item panel over this view.
import { createComputed, createEffect, createMemo, createResource, createSignal, For, getOwner, on, onCleanup, onMount, Show, untrack, type Accessor, type JSX } from "solid-js";
import { relocate } from "../navGuard";
import { Button } from "../ui/Button";
import { errorCode, errorReason, isApiError, type ApiClient } from "../api/client";
import { allowsBoardSelfJoin, boardMembershipGuidance, hasQueryFeature, hasTitleSearch } from "../features";
import type { ConnectionState } from "../api/sse";
import { BOARD_ROLES_FEATURE, OWNER_ACTIVITY_FEATURE, UNIFIED_COLUMN_FEATURE, type BoardInfo, type BoardSummary, type Cursor, type EventEnvelope, type ItemCard, type StatusCategory } from "../api/types";
import { attachDnd } from "../dnd/dnd";
import { isStale, STALE_OPTIONS } from "../filters";
import { matchesPrFilter, parsePrFilter } from "../pullRequests";
import { hashQuery, itemHash, parseUnifiedRoute, UNIFIED_HASH, withAttachment, withQuery } from "../route";
import type { KnownCard, PaletteKit, PaletteProvider } from "../search/providers";
import { SearchField } from "../ui/SearchField";
import { createViewSearch, modalOpen } from "../search/viewSearch";
import { keyLabel, QUICK_OPEN, registerShortcut, shortcutKey } from "../ui/shortcuts";
import { itemOpener, type Openable } from "./itemOpener";
import { listAgents } from "../store/agents";
import { BoardController } from "../store/controller";
import { applyServerPage, CATEGORY_LABEL, categoryOf, categoryVisibleInArea, newServerColumn, resetServerColumn, serverHasMore, statusNote, targetStatus, unifiedColumn, unifiedItemHash, unifiedRowHref, UNIFIED_CATEGORIES, type ServerColumn, type UnifiedBoard, type UnifiedEntry } from "../store/unified";
import { autoRetryDelay, PageQueue } from "../store/unifiedLoad";
import { boardResource } from "./BoardPicker";
import { MenuButton, type MenuItem } from "../ui/Menu";
import { priorityName } from "../ui/Glyph";
import { StatusGlyph } from "../ui/StatusGlyph";
import { DropMessage, type PendingDrop } from "./BoardView";
import { readPreference, askForDropMessage, writePreference } from "../settings";
import { bridge, type View } from "./bridge";
import { Entries } from "./entries";
import { Card } from "./Card";
import { minuteNow } from "./clock";
import { HEX, OVERSCAN, PREFETCH, rowHeight, type BoardCtx } from "./context";
import type { InboxUi } from "./Inbox";
import { lazyPanel } from "./lazy";
import type { GroupedListHandle, ListGroup } from "./ListView";
import { createMultiBoardPanelState, MultiBoardItemPanel, MultiBoardStream, readScopedBoard } from "./multiBoard";
import { propertyPicker, propertyShortcuts } from "./properties";
import type { PresenceUi } from "./Presence";
import { hasPullRequests } from "./PullRequests";
import { createToast, Topbar, type Drawer } from "./Topbar";
import type { WaitingUi } from "./Waiting";
import type { Identity } from "../session";
import { redactText } from "../safeLinks";
import { egressText, setHash } from "../egress";
import { type UnifiedFilterState, unifiedFiltersToServerText, UnifiedFilterController, type UnifiedScope } from "../store/unifiedFilter";

const Palette = lazyPanel(() => import("../search/Palette").then((m) => m.Palette), "quick open");
const GroupedList = lazyPanel(() => import("./ListView").then((m) => m.GroupedList), "the list");
const NoMatches = lazyPanel(() => import("./NoMatches").then((m) => m.NoMatches), "the filter summary");

/** Cards per server page: the board view's default per status. */
const SERVER_PAGE = 50;
/** The most boards one `get_unified_column` names; more, and it asks for every board. */
const MAX_NAMED_BOARDS = 200;

export const pagingReady = (selfJoinAllowed: boolean, loading: Accessor<number>): boolean =>
  !selfJoinAllowed || loading() === 0;
export const resetOnEverySnapshot = (selfJoinAllowed: boolean, reset: () => void) =>
  selfJoinAllowed ? undefined : reset;

export function pageBoardIds(shown: ReadonlySet<string>, total: number, explicit: boolean, selfJoinAllowed = false): string[] | undefined {
  const subset = shown.size !== total;
  return shown.size <= MAX_NAMED_BOARDS && (selfJoinAllowed ? explicit && subset : explicit || subset) ? [...shown] : undefined;
}

/**
 * Scope for server-side unified filtering: returns `{ boards }` for a named
 * subset up to `MAX_NAMED_BOARDS`, `{ all_boards: true }` when every readable
 * board is included, or `null` to fall back to client filtering when an
 * explicit subset exceeds `MAX_NAMED_BOARDS` (so totals match the selection).
 */
export function filterBoardScope(
  shown: ReadonlySet<string>,
  total: number,
  explicit: boolean,
  selfJoinAllowed = false,
): UnifiedScope | null {
  const boardIds = pageBoardIds(shown, total, explicit, selfJoinAllowed);
  if (boardIds !== undefined) return { boards: boardIds };
  return shown.size !== total ? null : { all_boards: true };
}

type Category = Exclude<StatusCategory, "unknown">;

/** Automatic retries of a former slug's `get_board` after a retryable failure, the first after this many ms (doubling). */
const ALIAS_RETRIES = 3;
const ALIAS_RETRY_MS = 1000;

/** Resolves the active alias within the current set of readable boards. */
export function watchBoardAlias(
  boards: Accessor<readonly unknown[]>,
  target: Accessor<string | undefined>,
  lookup: (slug: string) => Promise<BoardInfo> | undefined,
  found: (slug: string, id: string) => void,
  onPending?: (pending: boolean) => void,
): void {
  createEffect(() => {
    boards();
    const slug = target();
    if (slug === undefined) {
      onPending?.(false);
      return;
    }
    let started = false;
    const cancel = readScopedBoard(
      () => {
        const req = lookup(slug);
        started = req !== undefined;
        onPending?.(started);
        return req;
      },
      (info) => {
        if (info) found(slug, info.board.id);
        onPending?.(false);
      },
      ALIAS_RETRY_MS, ALIAS_RETRIES,
    );
    onCleanup(() => {
      cancel();
      if (started) onPending?.(false);
    });
  });
}

export interface UnifiedViewProps {
  mine?: boolean;
  client: ApiClient;
  /** Who the session is signed in as (`session.ts`). */
  identity: Identity;
  /** The item whose panel is open over the view, if any. */
  item: () => { slug: string; number: number } | null;
  replaceItem: (hash: string) => void;
  inbox: InboxUi | null;
  presence: PresenceUi | null;
  waiting?: WaitingUi | null;
  onUnauthorized: () => void;
}

/** Loads the board list, then shows the view over it. */
export function UnifiedView(props: UnifiedViewProps): JSX.Element {
  const { boards } = boardResource(props);
  const initial = createMemo((list: BoardSummary[] | undefined) => list ?? (boards.error ? undefined : boards()));
  return (
    <Show when={initial() || !boards.error} fallback={
      <div class="app">
        <Topbar client={props.client} identity={props.identity} title={props.mine ? "My tasks" : "Unified"} inbox={props.inbox} />
        <p class="notice error">Could not load boards.</p>
      </div>
    }>
      <Show when={initial()} keyed fallback={<p class="muted unified-loading">Loading…</p>}>
        {(list) => Unified(props, list)}
      </Show>
    </Show>
  );
}

export default UnifiedView;

/** One board in the view: its controller, store bridge and card context. */
interface Entry extends UnifiedBoard {
  controller: BoardController;
  view: View;
  ctx: BoardCtx;
}

function Unified(props: UnifiedViewProps, boards: readonly BoardSummary[]): JSX.Element {
  const scope = props.mine ? "mine" : "unified";
  const base = props.mine ? "#/mine" : UNIFIED_HASH;
  const viewKey = `board.view.${scope}`;
  const boardKey = `board.${scope}.boards`;
  const manifest = props.client.manifest;
  const selfJoinAllowed = allowsBoardSelfJoin(manifest?.features);
  const roles = manifest?.features.includes(BOARD_ROLES_FEATURE) ?? false;
  const prFeature = hasPullRequests(manifest);
  const ownerActivity = manifest?.features.includes(OWNER_ACTIVITY_FEATURE) ?? false;
  const serverOrder = manifest?.features.includes(UNIFIED_COLUMN_FEATURE) ?? false;
  const hasQuery = hasQueryFeature(manifest);
  let serverFilter: UnifiedFilterController | null = null;
  const [filterVersion, setFilterVersion] = createSignal(0, { equals: false });
  const [dragging, setDragging] = createSignal<string | null>(null);
  const [conn, setConn] = createSignal<ConnectionState>("connecting");
  const { notify, view: toast, dispose: disposeToast } = createToast();
  const [announcement, setAnnouncement] = createSignal("");
  const [failed, setFailed] = createSignal<readonly string[]>([]);
  const [listView, setListView] = createSignal(serverOrder && readPreference(viewKey).list === true);
  const [listOrder, setListOrder] = createSignal<() => Iterable<string>>();
  let layoutToggle: HTMLDivElement | undefined;
  let listApi: GroupedListHandle | undefined;
  const focusLayoutControl = (): void => {
    const button = layoutToggle?.querySelector<HTMLElement>('button[aria-pressed="true"]');
    if (!button) return;
    button.scrollIntoView({ block: "nearest", inline: "nearest" });
    button.focus({ preventScroll: true });
  };
  const changeLayout = (list: boolean): void => {
    if (!serverOrder || dragging() || pageRequested()) return;
    const wasInRoot = root !== undefined && document.activeElement instanceof HTMLElement && root.contains(document.activeElement);
    setListView(list);
    writePreference(viewKey, { ...readPreference(viewKey), list });
    if (wasInRoot && list) {
      queueMicrotask(() => {
        if (document.activeElement === document.body) focusLayoutControl();
      });
    }
  };
  const picker = propertyPicker(notify, () => props.onUnauthorized(), (category) => categoryByName.get(category as Category)?.ids() ?? []);

  // Filters: the Board filter (remembered), then the board view's label, PR and stale filters.
  const saved = readPreference(boardKey);
  const [chosen, setChosen] = createSignal<readonly string[]>(Array.isArray(saved) ? saved.filter((id) => typeof id === "string") : []);
  const [status, setStatus] = createSignal("");
  const [priority, setPriority] = createSignal("");
  const [labelName, setLabelName] = createSignal("");
  const [prText, setPrText] = createSignal("");
  const [staleMs, setStaleMs] = createSignal(0);
  const prFilter = createMemo(() => (prFeature ? parsePrFilter(prText()) : null));
  /** The omni-search's text: filters every column in place, kept in the address as `?q=`. */
  const { query, setQuery, queryFilter, notice: searchNotice } = createViewSearch();
  const [paletteOpen, setPaletteOpen] = createSignal(false);
  let searchField: HTMLInputElement | undefined;
  const filtering = (): boolean => status() !== "" || priority() !== "" || labelName() !== "" || prFilter() !== null || staleMs() > 0 || query().trim() !== "";
  const clearFilters = (): void => {
    setQuery("");
    setStatus("");
    setPriority("");
    setLabelName("");
    setPrText("");
    setStaleMs(0);
  };

  const byId = new Entries<Entry>(getOwner());
  const boardSlug = (id: string): string | undefined => byId.get(id)?.slug;
  const [entries, setEntries] = createSignal<Entry[]>([]);
  const makeEntry = (summary: BoardSummary, order: number): Entry => {
    const controller = new BoardController(props.client.rpc, summary.id, {
      kind: "task", self: props.client.agent?.id ?? null, roles,
      onUnavailable: selfJoinAllowed ? undefined : () => {
        props.client.onBoardsChanged?.();
        stream.queueRestart();
        queueServerReset();
        queuePrune();
      },
    });
    onCleanup(() => controller.dispose());
    const view = bridge(controller.store);
    const entry: Entry = {
      id: summary.id,
      slug: summary.slug,
      name: summary.name,
      order,
      store: controller.store,
      controller,
      view,
      ctx: undefined as unknown as BoardCtx,
    };
    let lastSlug = summary.slug;
    const slug = createMemo(() => {
      view.board();
      return (lastSlug = controller.store.board()?.slug ?? lastSlug);
    });
    entry.ctx = {
      controller,
      store: controller.store,
      view,
      kind: "task",
      selfJoinAllowed,
      presence: props.presence,
      slug,
      boardSlug,
      dragging,
      filtering,
      sortedByActivity: () => false,
      ids: (status) => controller.store.columnIds(status),
      create: () => undefined,
      pickPriority: (id, anchor) => picker.pick("priority", entry.ctx, id, anchor),
      rpc: props.client.rpc,
      self: props.client.agent?.id ?? null,
      notify,
      boardChip: {
        slug,
        name: () => {
          view.board();
          return controller.store.board()?.name ?? summary.name;
        },
      },
      statusNote: (card) => {
        view.board();
        return statusNote(controller.store, card);
      },
      titleSearch: hasTitleSearch(manifest),
    };
    return entry;
  };
  const visible = (entry: Entry): boolean => {
    entry.view.board();
    return !entry.store.boardDeleted && !entry.store.boardUnavailable;
  };
  onCleanup(propertyShortcuts(picker, (id) => entryOf(id)?.ctx));
  // A board's current slug wins over another board's original one (renames
  // can hand one board's old slug to another), and a board that still exists
  // over a deleted one (which keeps its last slug).
  const bySlugOrAlias = (slug: string, held?: Entry): Entry | undefined => {
    const live = listed();
    const resolved = alias();
    return (
      live.find((entry) => entry.ctx.slug() === slug) ??
      held ??
      live.find((entry) => entry.slug === slug) ??
      entries().find((entry) => entry.ctx.slug() === slug || entry.slug === slug) ??
      (resolved?.slug === slug ? byId.get(resolved.id) : undefined)
    );
  };
  const listed = createMemo(() => entries().filter(visible), undefined, {
    equals: (a, b) => a.length === b.length && a.every((entry, i) => entry === b[i]),
  });
  /** The boards the Board filter keeps (all of them while it chooses none). */
  const included = createMemo((): Entry[] => {
    const ids = new Set(chosen());
    return listed().filter((entry) => ids.size === 0 || ids.has(entry.id));
  });
  const deletedBoards = createMemo(() =>
    entries().filter((entry) => {
      entry.view.board();
      return entry.store.boardDeleted;
    }).map((entry) => entry.name),
  );
  const unavailableBoards = createMemo(() => entries().filter((entry) => {
    entry.view.board();
    return entry.store.boardUnavailable;
  }).map((entry) => entry.name));
  const toggleBoard = (id: string, on: boolean): void => {
    const next = new Set(chosen());
    if (on) next.add(id);
    else next.delete(id);
    const ids = entries().map((entry) => entry.id).filter((entryId) => next.has(entryId));
    setChosen(ids);
    writePreference(boardKey, ids);
  };

  // Every label name on the included boards, for the label filter (labels are per board).
  const labelNames = createMemo(() => {
    const names = new Set<string>();
    for (const entry of included()) {
      entry.view.labels();
      for (const label of entry.store.labels()) if (label.applies_to !== "project") names.add(label.name);
    }
    return [...names].sort((a, b) => a.localeCompare(b));
  });
  /** A board's current slug and its label names, for the omni-search. */
  const slugOfBoard = (board: UnifiedBoard): string => board.store.board()?.slug ?? board.slug;
  const labelNameOn = (board: UnifiedBoard) => (id: string): string | undefined => board.store.label(id)?.name;
  const statuses = createMemo(() => props.mine ? included().flatMap((entry) => {
    entry.view.board();
    return entry.store.statuses().map((item) => ({
      id: `${entry.id}:${item.id}`,
      label: redactText(`${entry.ctx.slug()} · ${item.name}`),
    }));
  }) : []);
  const matches = (board: UnifiedBoard, card: ItemCard): boolean => {
    if (props.mine && (!props.client.agent || card.owner?.id !== props.client.agent.id)) return false;
    if (priority() && priority() !== card.priority) return false;
    if (status() && status() !== categoryOf(board.store, card) && status() !== `${board.id}:${card.status_id}`) return false;
    const name = labelName();
    if (name !== "" && !(card.labels ?? []).some((id) => board.store.label(id)?.name === name)) return false;
    const pr = prFilter();
    if (pr !== null && !matchesPrFilter(card.pull_requests, pr)) return false;
    if (staleMs() > 0 && !isStale(card, staleMs(), minuteNow())) return false;
    // Until the filter's chunk arrives (a moment, once), the query hides nothing.
    const f = queryFilter();
    return f === null || f(card, slugOfBoard(board), labelNameOn(board));
  };

  // Loading, then one stream for every board, resumed from the oldest board's cursor.
  const stream = new MultiBoardStream<Entry>({
    client: props.client,
    entries: byId,
    presence: props.presence,
    hasInbox: props.inbox !== null,
    poll: true,
    onState: setConn,
    onUnauthorized: props.onUnauthorized,
    onBoards: (boards) => {
      queuePrune();
      addBoards(boards);
    },
    onEvent: (envelope, entry) => {
      if (entry !== undefined) serverEvent(entry, envelope);
      serverFilter?.applyEvent(envelope);
      props.waiting?.applyBoardEvent(envelope);
    },
  });
  // Each board's load (and later reload: a reset, an overflow) restarts the
  // stream from the oldest loaded cursor, so live updates start with the
  // first board loaded and a slow or failing board holds up no other; a board
  // that loads later, from an older cursor, gets its events replayed.
  const [loading, setLoading] = createSignal(0);
  const boardsReady = (): boolean => pagingReady(selfJoinAllowed, loading);
  const addBoards = (boards: readonly BoardSummary[]): void => {
    const added: Entry[] = [];
    for (const summary of boards) {
      if (byId.get(summary.id) !== undefined) continue;
      const order = byId.size;
      const entry = byId.open(summary.id, () => {
        const entry = makeEntry(summary, order);
        onCleanup(stream.attach(entry, {
          onSubsequent: () => {
            void props.waiting?.feed.load();
            if (selfJoinAllowed) queueServerReset();
            serverFilter?.refresh();
          },
          onAny: resetOnEverySnapshot(selfJoinAllowed, () => {
            queueServerReset();
            serverFilter?.refresh();
          }),
        }));
        return entry;
      });
      added.push(entry);
    }
    if (added.length === 0) return;
    setLoading((n) => n + added.length);
    setEntries((held) => [...held, ...added]);
    for (const entry of added) {
      void stream.load(entry).catch((error: unknown) => {
        if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
        else if (byId.get(entry.id) === entry) setFailed((names) => [...names, entry.name]);
      }).finally(() => setLoading((n) => n - 1));
    }
  };
  onCleanup(() => {
    stream.dispose();
    byId.dropAll();
    disposeToast();
  });

  if (hasQuery) {
    const sf = new UnifiedFilterController(
      props.client.rpc,
      (cards: readonly ItemCard[], cur: Cursor) => {
        const grouped = new Map<string, ItemCard[]>();
        for (const card of cards) {
          const list = grouped.get(card.board_id);
          if (list !== undefined) list.push(card);
          else grouped.set(card.board_id, [card]);
        }
        for (const [boardId, batch] of grouped) {
          byId.get(boardId)?.controller.applyForeignCards(batch, cur);
        }
      },
      () => setFilterVersion(0),
      notify,
    );
    serverFilter = sf;
    onCleanup(() => sf.dispose());
    createEffect(() => {
      const selectedBoards = included();
      const rawStatus = status();
      let statusName: string | undefined;
      let statusBoardId: string | undefined;
      let fallbackToClient = false;

      if (Boolean(props.mine) && !props.client.agent) {
        // Tokenless local human has no agent identity for `owner:@me`; client shows 0.
        fallbackToClient = true;
      } else if (chosen().length > 0 && selectedBoards.length === 0) {
        fallbackToClient = true;
      } else if (rawStatus.includes(":")) {
        const sep = rawStatus.indexOf(":");
        const bId = rawStatus.slice(0, sep);
        const sId = rawStatus.slice(sep + 1);
        const target = selectedBoards.find((e) => e.id === bId);
        target?.view.board();
        const resolvedName = target?.store.status(sId)?.name;
        if (resolvedName !== undefined) {
          statusBoardId = bId;
          statusName = resolvedName;
        } else {
          fallbackToClient = true;
        }
      }

      if (fallbackToClient) {
        void sf.setFilter("", { all_boards: true });
        return;
      }

      const state: UnifiedFilterState = {
        mine: Boolean(props.mine),
        status: rawStatus,
        statusName,
        priority: priority(),
        labelName: labelName(),
        prFilter: prFilter(),
        staleMs: staleMs(),
      };
      const text = unifiedFiltersToServerText(state, query());
      let scope: UnifiedScope;
      if (statusBoardId !== undefined) {
        scope = { boards: [statusBoardId] };
      } else {
        const shownIds = new Set(selectedBoards.map((e) => e.id));
        const resolvedScope = filterBoardScope(shownIds, entries().length, chosen().length !== 0, selfJoinAllowed);
        if (resolvedScope === null) {
          void sf.setFilter("", { all_boards: true });
          return;
        }
        scope = resolvedScope;
      }
      void sf.setFilter(text, scope);
    });
  }

  // The daemon's cross-board order for boards with snapshots.
  const server = new Map<Category, ServerColumn>(UNIFIED_CATEGORIES.map((category) => [category, newServerColumn()]));
  const [serverTick, setServerTick] = createSignal(0, { equals: false });
  /** Whether a column or list group is on the screen now. Without a layout (a unit test), every category is. */
  const columnVisible = (category: string): boolean => {
    const column = root?.querySelector(`[data-status="${category}"]`);
    if (root === undefined || column === null || column === undefined) return true;
    const vertical = listView();
    const container = vertical ? (root.querySelector<HTMLElement>(".board-list") ?? root) : root;
    return categoryVisibleInArea(
      container.getBoundingClientRect(),
      column.getBoundingClientRect(),
      { width: window.innerWidth, height: window.innerHeight },
      vertical,
    );
  };
  // At most two pages in flight (`store/unifiedLoad.ts`): first pages before
  // later pages, the visible columns first, then the workflow order. (The
  // columns' own effects add their jobs, in no fixed order.)
  const workflow = (category: string): number => UNIFIED_CATEGORIES.indexOf(category as Category);
  const pageQueue = new PageQueue((job) => (job.first ? 0 : 20) + (columnVisible(job.category) ? 0 : 10) + workflow(job.category));
  const retryTimers = new Set<ReturnType<typeof setTimeout>>();
  let closed = false;
  onCleanup(() => {
    closed = true;
    pageQueue.clear();
    for (const timer of retryTimers) clearTimeout(timer);
    retryTimers.clear();
  });
  const loadServerPage = (category: Category, manual: boolean): void => {
    const column = server.get(category);
    if (closed || column === undefined || !serverOrder || !boardsReady() || column.loading || !serverHasMore(column)) return;
    if (column.failed && !manual) return;
    const shown = included().filter((entry) => entry.store.cursor !== null);
    if (shown.length === 0) {
      // No board to show: nothing more to load (the next page, if any, was another selection's).
      column.through = null;
      column.next = undefined;
      column.failed = false;
      setServerTick(0);
      return;
    }
    const generation = column.generation;
    column.loading = true;
    setServerTick(0);
    const shownIds = new Set(shown.map((entry) => entry.id));
    const boards = pageBoardIds(shownIds, entries().length, chosen().length !== 0, selfJoinAllowed);
    const params = { category, boards, limit: SERVER_PAGE, after: column.next ?? undefined };
    /** The column, while this request is still its current one. */
    const current = (): ServerColumn | undefined => {
      const now = server.get(category);
      return now !== undefined && now.generation === generation && !closed ? now : undefined;
    };
    const send = (attempt: number): void =>
      pageQueue.add({
        category,
        first: column.next === null,
        run: async () => {
          if (current() === undefined) return;
          try {
            const page = await props.client.rpc("get_unified_column", params);
            const now = current();
            if (now === undefined) return;
            applyServerPage(
              now,
              page,
              (id) => {
                const entry = byId.get(id);
                return entry !== undefined && shownIds.has(id) && visible(entry) ? entry : undefined;
              },
              (board, cards, cursor) => (board as Entry).controller.applyForeignCards(cards, cursor),
            );
            setServerTick(0);
          } catch (error: unknown) {
            const now = current();
            if (now === undefined) return;
            // A busy daemon: the same request again, after a jittered wait.
            // The column shows "Loading…" until the last retry fails.
            const delay = autoRetryDelay(error, attempt);
            if (delay !== undefined) {
              const timer = setTimeout(() => {
                retryTimers.delete(timer);
                if (current() !== undefined) send(attempt + 1);
              }, delay);
              retryTimers.add(timer);
              return;
            }
            now.loading = false;
            now.failed = true;
            setServerTick(0);
            if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
          }
        },
      });
    send(0);
  };
  let resetQueued = false;
  const queueServerReset = (): void => {
    if (!serverOrder) return;
    for (const column of server.values()) resetServerColumn(column);
    if (resetQueued) return;
    pageQueue.clear();
    resetQueued = true;
    queueMicrotask(() => {
      resetQueued = false;
      for (const category of server.keys()) loadServerPage(category, false);
    });
  };
  createEffect(() => {
    chosen();
    if (boardsReady()) queueServerReset();
  });
  /** A stream event that moves cards in the order without touching their versions. */
  const serverEvent = (entry: Entry, envelope: EventEnvelope): void => {
    if (!serverOrder) return;
    const data = typeof envelope.data === "object" && envelope.data !== null ? (envelope.data as Record<string, unknown>) : {};
    if (envelope.kind === "column_reranked") {
      // Ranks changed in one status: its category's pages are stale.
      const status = typeof data.status_id === "string" ? entry.store.status(data.status_id) : undefined;
      if (status === undefined || status.category === "unknown") queueServerReset();
      else {
        const column = server.get(status.category);
        if (column !== undefined) {
          resetServerColumn(column);
          queueMicrotask(() => loadServerPage(status.category as Category, false));
        }
      }
    } else if (envelope.kind === "board_updated") {
      // A renamed board moves in the order.
      const fields = Array.isArray(data.fields) ? data.fields : undefined;
      if (fields === undefined || fields.includes("slug")) queueServerReset();
    }
  };

  // The six workflow category models, shared by Board columns and List groups outside the layout switch.
  const categories: UnifiedCategoryModel[] = UNIFIED_CATEGORIES.map((category) => {
    const serverCol = (): ServerColumn | null => {
      serverTick();
      return serverOrder ? (server.get(category) ?? null) : null;
    };
    const sfActive = (): boolean => {
      filterVersion();
      return serverFilter !== null && serverFilter.active;
    };
    const sfIds = (): readonly string[] => {
      filterVersion();
      return serverFilter !== null ? serverFilter.idsFor(category) : [];
    };
    const catEntries = createMemo(() => {
      if (sfActive()) {
        // Server filter: entries for the held cards in filtered IDs, by board.
        const result: UnifiedEntry[] = [];
        for (const id of sfIds()) {
          for (const entry of included()) {
            entry.view.card(id);
            if (entry.store.card(id) !== undefined) {
              result.push({ id, board: entry });
              break;
            }
          }
        }
        return result;
      }
      const col = serverCol();
      for (const board of included()) {
        board.view.board();
        board.view.labels();
        for (const status of board.store.statuses()) {
          if (status.category !== category) continue;
          board.view.column(status.id);
          const ids = col === null ? board.store.columnIds(status.id) : board.store.heldIds(status.id);
          for (const id of ids) board.view.card(id);
        }
      }
      return unifiedColumn(included(), category, matches, col === null ? { kind: "loaded" } : { kind: "server", through: col.through });
    }, undefined, { equals: false });
    const rowOrder = createMemo(() => ({ rows: catEntries().map((entry) => entry.id) }), undefined, { equals: false });
    const ids = (): readonly string[] => rowOrder().rows;
    const stats = createMemo(() => {
      const selected = status();
      let canMatch = !selected;
      let total = 0;
      let loaded = 0;
      const more: StatusPage[] = [];
      const failed: StatusPage[] = [];
      for (const entry of included()) {
        entry.view.board();
        for (const { id, category: group } of entry.store.statuses()) {
          if (group !== category) continue;
          if (selected && selected !== group && selected !== `${entry.id}:${id}`) continue;
          canMatch = true;
          entry.view.column(id);
          total += entry.store.total(id);
          if (serverOrder) continue;
          loaded += entry.store.columnIds(id).length;
          if (entry.store.hasMore(id)) more.push({ entry, id });
          if (entry.store.pageError(id)) failed.push({ entry, id });
        }
      }
      return { total, loaded, more, failed, canMatch };
    });
    const hasMore = (): boolean => {
      filterVersion();
      if (sfActive()) return serverFilter!.hasMore(category);
      const column = serverCol();
      return column ? stats().canMatch && serverHasMore(column) : stats().more.length > 0;
    };
    const sfTotal = (): number | undefined => {
      filterVersion();
      if (!sfActive()) return undefined;
      const t = serverFilter!.total(category);
      if (t !== undefined) return t;
      return serverFilter!.loaded && !serverFilter!.truncated ? 0 : undefined;
    };
    const count = (): number | string => {
      const serverMatch = sfTotal();
      if (props.mine && serverMatch !== undefined) return serverMatch;
      return props.mine ? `${ids().length}${hasMore() ? "+" : ""}` : stats().total;
    };
    return {
      category,
      title: CATEGORY_LABEL[category],
      entries: catEntries,
      rowOrder,
      ids,
      stats,
      hasMore,
      count,
      label: (): number | string => {
        const serverMatch = sfTotal();
        if (serverMatch !== undefined) {
          return !props.mine && filtering() ? `${serverMatch}/${stats().total}` : serverMatch;
        }
        return !props.mine && filtering() ? `${ids().length}/${count()}` : count();
      },
      server: serverCol,
      filterActive: sfActive,
      filterLoading: (): boolean => {
        filterVersion();
        return serverFilter?.loading ?? false;
      },
      filterPaging: (): boolean => {
        filterVersion();
        return serverFilter?.pagingGroup(category) ?? false;
      },
      filterError: (): string | null => {
        filterVersion();
        return serverFilter?.error ?? null;
      },
      filterGroupError: (): string | undefined => {
        filterVersion();
        return serverFilter?.groupError(category);
      },
      loadMoreFilter: (retry: boolean): void => {
        if (retry && serverFilter?.error !== null) {
          serverFilter?.refresh();
        } else {
          void serverFilter?.loadMoreFiltered(category, retry);
        }
      },
    };
  });
  const categoryByName = new Map<Category, UnifiedCategoryModel>(categories.map((cat) => [cat.category, cat]));
  const listGroups: ListGroup[] = categories.map((cat) => ({
    id: cat.category,
    name: cat.title,
    category: cat.category,
    rowOrder: cat.rowOrder,
    get rows() { return cat.rowOrder().rows; },
    get count() { return cat.label(); },
  }));
  const entryOf = (task: string): Entry | undefined => {
    for (const entry of entries()) {
      if (!entry.store.boardDeleted && !entry.store.boardUnavailable && entry.store.card(task) !== undefined) return entry;
    }
    return undefined;
  };

  const move = (entry: Entry, task: string, category: StatusCategory): void => {
    if (entry.store.member === false) return;
    const card = entry.store.card(task);
    if (card === undefined) return;
    const label = `${entry.ctx.slug()}#${card.number}`;
    if (categoryOf(entry.store, card) === category) {
      notify(`Cards keep their board's order here: reorder ${label} on its board.`);
      return;
    }
    const target = targetStatus(entry.store, category);
    if (target === undefined) {
      notify(`Board ${entry.ctx.slug()} has no ${CATEGORY_LABEL[category as keyof typeof CATEGORY_LABEL]} status.`);
      return;
    }
    // The board view's "ask for a message" setting applies here too.
    if (askForDropMessage()) {
      setPendingDrop({ entry, drop: { task, status: target.id, position: "bottom", label, to: target.name } });
      return;
    }
    send(entry, task, target.id, label);
  };
  const send = (entry: Entry, task: string, status: string, label: string, message?: string): void => {
    if (entry.store.member === false) return;
    void entry.controller.move(task, status, "bottom", message).then((result) => {
      if (result.ok || entry.controller.isDisposed) return;
      if (result.notMember) notify(boardMembershipGuidance(`Join board ${entry.ctx.slug()} to move ${label}.`, selfJoinAllowed, result.error));
      else if (errorReason(result.error) === "mark_duplicate_required") notify(`Use “Mark as duplicate of…” in ${label}'s panel to close it as a duplicate.`);
      else if (result.ownerOnly !== undefined) {
        const owner = result.ownerOnly.owner;
        notify(owner !== null ? `Only @${owner.name} or a board admin can move ${label}.` : `Only a board admin can move unowned cards on board ${entry.ctx.slug()}.`);
      } else if (result.conflict) notify(`${label} changed meanwhile; it is back where its board has it.`);
      else if (isApiError(result.error) && result.error.code === "unauthorized") props.onUnauthorized();
      // The app shows its own "not allowed" toast for every 403.
      else if (isApiError(result.error) && result.error.code === "forbidden") return;
      else notify(`Could not move ${label}: ${result.error instanceof Error ? result.error.message : "error"}`);
    });
  };

  const [pendingDrop, setPendingDrop] = createSignal<{ entry: Entry; drop: PendingDrop } | null>(null);

  /** Stable id and key of the task actually opened, cleared after focus restoration. */
  let openedItem: { key: string; id: string } | null = null;
  const resolveItemId = (entry: Entry, number: number): string | undefined => {
    const key = `${entry.id} ${number}`;
    if (openedItem?.key === key && entry.store.card(openedItem.id)?.number === number) return openedItem.id;
    for (const status of entry.store.statuses()) {
      for (const id of entry.store.heldIds(status.id)) {
        if (entry.store.card(id)?.number === number) return id;
      }
    }
    return undefined;
  };
  /** A task of this view, as the opener takes it (a click or Enter: the page; `Space`: the peek). */
  const openable = (entry: Entry, number: number, id?: string): Openable => {
    const key = `${entry.id} ${number}`;
    return {
      key,
      go: () => {
        openedItem = id === undefined ? null : { key, id };
        setHash(unifiedRowHref(entry.ctx.slug(), number, query(), base));
      },
    };
  };
  const openItem = (entry: Entry, number: number, id?: string): void => opener.open(openable(entry, number, id));
  const drawer = createSignal<Drawer>(null);
  createEffect(() => {
    if (props.item() !== null) drawer[1](null);
  });
  const itemExit = (): string | undefined => props.item() === null ? undefined : withQuery(base, egressText(query()));
  const closeItem = (): void => {
    const to = itemExit();
    if (to !== undefined) setHash(to);
  };
  const pageOpen = (): boolean => opener.pageOpen();
  const pageRequested = (): boolean => pageOpen() || ((open() !== null || aliasPending()) && opener.layout() === "page");
  const layoutAvailable = (): boolean => serverOrder && !pageRequested() && pendingDrop() === null && !modalOpen() && dragging() === null;
  if (serverOrder) {
    onCleanup(registerShortcut({ id: "board.layout", key: "v", scope: "board", label: "Switch board layout", when: layoutAvailable, run: () => changeLayout(!listView()) }));
  }
  const layoutKey = shortcutKey("board.layout");
  // `/` goes to the search field; ⌘K / Ctrl+K opens quick open (also from a field).
  onCleanup(registerShortcut({ id: "search.focus", key: "/", scope: "board", label: "Search", when: () => !pageOpen(), run: () => searchField?.focus() }));
  onCleanup(registerShortcut({ ...QUICK_OPEN, when: () => pendingDrop() === null && !modalOpen(), run: () => setPaletteOpen(true) }));
  /** What quick open lists: every shown board's loaded cards, the daemon's title search, then boards returned by the board list (plus Unified). */
  const paletteProviders = ({ loadedCards, titleSearch, boards }: PaletteKit): PaletteProvider[] => {
    const slugOf = (board: string): string | undefined => byId.get(board)?.ctx.slug();
    const describe = (card: ItemCard, slug: string) => {
      const entry = byId.get(card.board_id);
      return {
        status: entry?.store.status(card.status_id),
        fallbackStatus: CATEGORY_LABEL[card.status_category as keyof typeof CATEGORY_LABEL],
        // A board this view has (shown or not) opens the item's page here, through the
        // opener (also when it is open as the peek); another (created since the view
        // loaded) opens it on its own board.
        open: () => {
          if (entry !== undefined) openItem(entry, card.number);
          else setHash(itemHash(slug, "task", card.number));
        },
      };
    };
    const known = function* (): Iterable<KnownCard> {
      for (const entry of included()) {
        for (const status of entry.store.statuses()) {
          for (const id of entry.store.heldIds(status.id)) {
            const card = entry.store.card(id);
            if (card === undefined) continue;
          const slug = slugOfBoard(entry);
          yield { card, slug, labelName: labelNameOn(entry), ...describe(card, slug) };
          }
        }
      }
    };
    const server = titleSearch("daemon", props.client, { kind: "task", slugOf, describe });
    const boardsProvider = boards("boards", props.client);
    return server === null ? [loadedCards("unified", known), boardsProvider] : [loadedCards("unified", known), server, boardsProvider];
  };

  let root: HTMLElement | undefined;
  let suppressClick = false;
  onMount(() => {
    if (!root) return;
    const detach = attachDnd({
      root,
      row: rowHeight,
      ids: (category) => categoryByName.get(category as Category)?.ids() ?? [],
      statuses: () => UNIFIED_CATEGORIES,
      canDrag: (task) => {
        if (listView()) return false;
        const entry = entryOf(task);
        return entry !== undefined && !entry.store.isPending(task) && entry.store.member !== false;
      },
      drop: (task, category) => {
        const entry = entryOf(task);
        if (entry !== undefined) move(entry, task, category as StatusCategory);
      },
      label: (task) => {
        const entry = entryOf(task);
        const card = entry?.store.card(task);
        return entry && card ? `${entry.ctx.slug()}#${card.number} ${card.title}` : task;
      },
      statusName: (category) => CATEGORY_LABEL[category as keyof typeof CATEGORY_LABEL] ?? "column",
      announce: setAnnouncement,
      dragging: (task) => {
        setDragging(task);
        if (task === null) {
          suppressClick = true;
          setTimeout(() => (suppressClick = false), 0);
        }
      },
    });
    const cardAt = (target: EventTarget | null): { entry: Entry; number: number; id: string } | undefined => {
      if (!(target instanceof Element) || target.closest("a, button, input, textarea, select")) return undefined;
      const id = target.closest<HTMLElement>("[data-task]")?.dataset.task;
      const entry = id === undefined ? undefined : entryOf(id);
      const card = id === undefined ? undefined : entry?.store.card(id);
      return entry && card && id !== undefined ? { entry, number: card.number, id } : undefined;
    };
    const onClick = (e: MouseEvent): void => {
      if (suppressClick || e.button !== 0) return;
      const hit = cardAt(e.target);
      if (hit) openItem(hit.entry, hit.number, hit.id);
    };
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== "Enter" || dragging() !== null) return;
      const hit = e.target instanceof HTMLElement && e.target.dataset.task !== undefined ? cardAt(e.target) : undefined;
      if (!hit) return;
      e.preventDefault();
      openItem(hit.entry, hit.number, hit.id);
    };
    root.addEventListener("click", onClick);
    root.addEventListener("keydown", onKey);
    onCleanup(() => {
      detach();
      root?.removeEventListener("click", onClick);
      root?.removeEventListener("keydown", onKey);
    });
  });

  const [alias, setAlias] = createSignal<{ slug: string; id: string }>();
  const [aliasPending, setAliasPending] = createSignal(false);
  watchBoardAlias(
    listed, createMemo(() => props.item()?.slug),
    (slug) => bySlugOrAlias(slug) ? undefined : props.client.rpc("get_board", { board: slug }),
    (slug, id) => {
      if (byId.get(id)) setAlias({ slug, id });
    },
    setAliasPending,
  );
  // The open item's board, and what its panel needs.
  const open = createMemo<{ entry: Entry; number: number; slug: string } | null>((held) => {
    const item = props.item();
    if (item === null) return null;
    let bound: Entry | undefined;
    if (held?.slug === item.slug && held.number === item.number && byId.get(held.entry.id) === held.entry) {
      held.entry.view.board();
      if (!held.entry.store.boardDeleted) bound = held.entry;
    }
    const entry = bySlugOrAlias(item.slug, bound);
    if (entry === undefined) return null;
    entry.view.board();
    return !selfJoinAllowed && entry.store.boardDeleted ? null : { entry, ...item };
  }, null);
  let pruneQueued = false;
  const queuePrune = (): void => {
    if (pruneQueued || selfJoinAllowed) return;
    pruneQueued = true;
    queueMicrotask(() => {
      pruneQueued = false;
      if (closed) return;
      const size = byId.size;
      stream.pruneUnavailable(open()?.entry, (entry) => {
        stream.drop(entry);
        byId.drop(entry.id);
        if (alias()?.id === entry.id) setAlias(undefined);
      });
      if (byId.size !== size) setEntries(byId.values());
    });
  };
  createEffect(() => {
    open();
    queuePrune();
  });
  const opener = itemOpener({
    root: () => root,
    drawer: drawer[0],
    openKey: () => {
      const current = open();
      return current === null ? null : `${current.entry.id} ${current.number}`;
    },
    card: (id) => {
      const entry = entryOf(id);
      const card = entry?.store.card(id);
      return entry === undefined || card === undefined ? undefined : openable(entry, card.number, id);
    },
    order: function* () {
      if (listView()) return yield* listOrder()?.() ?? [];
      for (const cat of categories) yield* cat.ids();
    },
    close: () => closeItem(),
    busy: () => pendingDrop() !== null || modalOpen(),
  });
  let openMeta: { id: string | undefined; layout: "page" | "peek" } | null = null;
  createComputed(() => {
    const current = open();
    if (current !== null) {
      openMeta = { id: untrack(() => resolveItemId(current.entry, current.number)), layout: opener.layout() };
    }
  });
  const visibleIn = (el: HTMLElement, box: DOMRect): boolean => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && r.bottom > box.top && r.top < box.bottom && r.right > box.left && r.left < box.right;
  };
  const fullyVisibleIn = (el: HTMLElement, box: DOMRect): boolean => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && r.top >= box.top - 1 && r.bottom <= box.bottom + 1 && r.left >= box.left - 1 && r.right <= box.right + 1;
  };
  const elementVisible = (el: HTMLElement, container: HTMLElement | null | undefined): boolean => {
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    if (r.bottom <= 0 || r.top >= window.innerHeight || r.right <= 0 || r.left >= window.innerWidth) return false;
    if (root !== undefined && !visibleIn(el, root.getBoundingClientRect())) return false;
    return container === null || container === undefined || visibleIn(el, container.getBoundingClientRect());
  };
  const elementFullyVisible = (el: HTMLElement, container: HTMLElement | null | undefined): boolean => {
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    if (r.top < -1 || r.bottom > window.innerHeight + 1 || r.left < -1 || r.right > window.innerWidth + 1) return false;
    if (root !== undefined && !fullyVisibleIn(el, root.getBoundingClientRect())) return false;
    return container === null || container === undefined || fullyVisibleIn(el, container.getBoundingClientRect());
  };
  // When a peek closes, reveal a clipped matching row/card or restore focus
  // to the matching row/card after a layout switch, else the active layout control.
  createEffect(
    on(
      open,
      (current, before) => {
        if (current !== null || before === null || before === undefined) return;
        const meta = openMeta;
        openMeta = null;
        const id = meta?.id ?? resolveItemId(before.entry, before.number);
        openedItem = null;
        if (meta?.layout !== "peek") return;
        queueMicrotask(() =>
          queueMicrotask(() => {
            if (open() !== null || drawer[0]() === "mine") return;
            const active = document.activeElement;
            const matchingActive =
              id !== undefined &&
              active instanceof HTMLElement &&
              active.dataset.task === id &&
              root?.contains(active) === true;
            if (matchingActive) {
              const scroller = listView() ? active.closest<HTMLElement>(".board-list") : active.closest<HTMLElement>(".column-scroll");
              if (!elementFullyVisible(active, scroller)) {
                active.scrollIntoView({ block: "nearest", inline: "nearest" });
                if (!elementVisible(active, scroller)) focusLayoutControl();
              }
              return;
            }
            if (active !== null && active !== document.body && active !== root) return;
            if (listView()) {
              if (id !== undefined && listApi?.focusItem(id)) return;
              focusLayoutControl();
            } else {
              const card = id !== undefined ? root?.querySelector<HTMLElement>(`[data-task="${CSS.escape(id)}"]`) : null;
              if (card?.isConnected) {
                card.scrollIntoView({ block: "nearest", inline: "nearest" });
                if (elementVisible(card, card.closest<HTMLElement>(".column-scroll"))) {
                  card.focus({ preventScroll: true });
                  return;
                }
              }
              focusLayoutControl();
            }
          }),
        );
      },
      { defer: true },
    ),
  );
  // The active route follows the board's current slug in the same history entry.
  createEffect(() => {
    const current = open();
    if (current === null) return;
    const shown = parseUnifiedRoute(location.hash, scope)?.item;
    if (shown?.number !== current.number || shown.slug !== current.slug) return;
    // The search the address carries wins (Back or Forward to it); typing never re-runs this.
    const q = untrack(() => (location.hash.includes("?") ? hashQuery(location.hash) : query()));
    const slug = current.entry.ctx.slug();
    const hash = withAttachment(unifiedRowHref(slug, current.number, q, base), shown.attachment ?? null);
    if (location.hash !== hash) props.replaceItem(hash);
  });
  const [agentsWanted, setAgentsWanted] = createSignal(false);
  createEffect(() => {
    if (open() !== null) setAgentsWanted(true);
  });
  const [agents] = createResource(agentsWanted, (wanted) => (wanted ? listAgents(props.client.rpc).catch(() => []) : []));
  const [panelMount, setPanelMount] = createSignal(0);
  const panelState = createMultiBoardPanelState(props.client);
  /** Remounts the panel on another item, or when it asks for a fresh mount. */
  const panelKey = (): string | undefined => {
    const current = open();
    return current === null ? undefined : `${current.entry.id} ${current.number} ${panelMount()}`;
  };

  addBoards(boards);
  stream.queueRestart();
  return (
    <div class="app">
      <Topbar
        client={props.client}
        identity={props.identity}
        drawer={drawer}
        itemExit={itemExit}
        pageOpen={pageOpen}
        title={props.mine ? "My tasks" : "Unified"}
        afterTitle={<span class="board-slug">{`${entries().length} ${entries().length === 1 ? "board" : "boards"}`}</span>}
        inbox={props.inbox}
        connection={conn()}
      />
      <div class="toolbar" inert={pageOpen()}>
        <Show when={serverOrder}>
          <div class="view-toggle" ref={layoutToggle} role="group" aria-label="Board layout" data-testid="view-toggle">
            {[false, true].map((next) => {
              const pressed = () => next === listView();
              return (
                <button
                  type="button"
                  class="ui-button"
                  data-size="sm"
                  data-variant={pressed() ? "secondary" : "ghost"}
                  disabled={!!dragging() || pageRequested()}
                  aria-disabled={!!dragging() || pageRequested()}
                  aria-pressed={pressed()}
                  aria-keyshortcuts={pressed() ? undefined : layoutKey}
                  onPointerEnter={next ? GroupedList.preload : undefined}
                  onFocus={next ? GroupedList.preload : undefined}
                  onClick={() => changeLayout(next)}
                >
                  {next ? "List" : "Board"}
                  <Show when={!pressed()}><kbd class="ui-button-shortcut" aria-hidden="true">{keyLabel(layoutKey)}</kbd></Show>
                </button>
              );
            })}
          </div>
        </Show>
        <div class="board-search">
          <SearchField label="Search tasks" placeholder="Search tasks" shortcut="/" value={query()} onInput={setQuery} onEnter={() => setPaletteOpen(true)} testid="board-search" ref={(el) => (searchField = el)} />
        </div>
        {searchNotice()}
        <BoardFilterMenu
          boards={listed}
          chosen={chosen}
          summary={() => (chosen().length === 0 ? "All" : `${included().length} of ${listed().length}`)}
          toggle={toggleBoard}
          clear={() => {
            setChosen([]);
            writePreference(boardKey, []);
          }}
        />
        <Show when={props.mine}>
          <label class="filter">
            <span>Status</span>
            <select
              data-testid="status-filter"
              ref={(select) => createEffect(() => {
                const options = statuses();
                if (status().includes(":") && !options.some((item) => item.id === status())) setStatus("");
                select.value = status();
              })}
              onChange={(event) => setStatus(event.currentTarget.value)}
            >
              <option value="">All statuses</option>
              <For each={UNIFIED_CATEGORIES}>{(category) => <option value={category}>{CATEGORY_LABEL[category]}</option>}</For>
              <For each={statuses()}>{(item) => <option value={item.id}>{item.label}</option>}</For>
            </select>
          </label>
          <label class="filter">
            <span>Priority</span>
            <select data-testid="priority-filter" value={priority()} onChange={(event) => setPriority(event.currentTarget.value)}>
              <option value="">All priorities</option>
              <For each={["urgent", "high", "medium", "low", "none"]}>{(value) => <option value={value}>{priorityName(value)}</option>}</For>
            </select>
          </label>
        </Show>
        <label class="filter">
          <span>Label</span>
          {/* Options by index, so no option's value holds an agent-written name. */}
          <select
            data-testid="label-filter"
            value={labelNames().includes(labelName()) ? String(labelNames().indexOf(labelName())) : ""}
            onChange={(e) => setLabelName(e.currentTarget.value === "" ? "" : (labelNames()[Number(e.currentTarget.value)] ?? ""))}
          >
            <option value="">All labels</option>
            <For each={labelNames()}>{(name, index) => <option value={String(index())}>{redactText(name)}</option>}</For>
          </select>
        </label>
        <Show when={prFeature}>
          <label class="filter">
            <span>PR</span>
            <input type="text" class="pr-filter" data-testid="pr-filter" placeholder="owner/repo#123 or owner/repo" maxLength={2048} spellcheck={false} value={prText()} onInput={(e) => setPrText(e.currentTarget.value)} />
          </label>
        </Show>
        <Show when={ownerActivity}>
          <label class="filter">
            <span>Stale</span>
            <select data-testid="stale-filter" value={String(staleMs())} onChange={(e) => setStaleMs(Number(e.currentTarget.value) || 0)}>
              <For each={STALE_OPTIONS}>{(option) => <option value={String(option.ms)}>{option.label}</option>}</For>
            </select>
          </label>
        </Show>
        <Show when={filtering()}>
          <Button variant="secondary" size="sm" testid="clear-filters" onClick={clearFilters}>
            Clear filters
          </Button>
        </Show>
      </div>
      <Show when={props.mine && chosen().length > included().length}>
        <p class="notice" role="status">Some selected boards are unavailable. Choose All boards to reset.</p>
      </Show>
      <Show when={failed().length > 0}>
        <div class="notice error" role="alert" data-testid="unified-failed">
          Could not load {redactText(failed().join(", "))}.
        </div>
      </Show>
      <Show when={deletedBoards().length > 0}>
        <div class="notice" role="status" data-testid="unified-deleted">
          Deleted meanwhile, so no longer shown: {redactText(deletedBoards().join(", "))}.
        </div>
      </Show>
      <Show when={unavailableBoards().length > 0}>
        <div class="notice" role="status" data-testid="unified-unavailable">
          Boards unavailable: {redactText(unavailableBoards().join(", "))}. {boardMembershipGuidance("", false)}
        </div>
      </Show>
      <Show when={loading() > 0}>
        <p class="muted unified-loading" role="status" data-testid="unified-loading">
          Loading {loading()} of {entries().length} boards…
        </p>
      </Show>
      <Show when={categories.some((cat) => cat.filterActive() && cat.filterError() !== null)}>
        <div class="notice error" role="alert" data-testid="filter-error">
          Could not filter tasks.{" "}
          <button type="button" class="retry" onClick={() => serverFilter?.refresh()}>Retry</button>
        </div>
      </Show>
      <main ref={root} class="board unified" data-testid="unified" data-kind="task" data-boards={included().length} inert={pageOpen()}>
        <Show
          when={serverOrder && listView()}
          fallback={
            <For each={categories}>
              {(model) => (
                <UnifiedColumn
                  model={model}
                  mine={props.mine}
                  filtering={filtering}
                  dragging={dragging}
                  entryOf={entryOf}
                  loadMore={(manual) => loadServerPage(model.category, manual)}
                />
              )}
            </For>
          }
        >
          <GroupedList
            viewKey={viewKey}
            ariaLabel={props.mine ? "My tasks list" : "Unified task list"}
            groups={() => listGroups}
            card={(id) => {
              const entry = entryOf(id);
              if (entry === undefined) return undefined;
              entry.view.card(id);
              return entry.store.card(id);
            }}
            label={(id, card) => {
              const entry = byId.get(card.board_id);
              if (entry === undefined) return undefined;
              entry.view.labels();
              return entry.store.label(id);
            }}
            board={(card) => {
              const entry = byId.get(card.board_id);
              if (entry === undefined) return undefined;
              entry.view.board();
              const b = entry.store.board();
              return { slug: b?.slug ?? entry.slug, name: b?.name ?? entry.name };
            }}
            status={(card) => {
              const entry = byId.get(card.board_id);
              if (entry === undefined) return undefined;
              entry.view.board();
              const st = entry.store.status(card.status_id);
              if (st === undefined) return undefined;
              return { name: st.name, color: st.color && HEX.test(st.color) ? st.color : undefined, note: statusNote(entry.store, card) };
            }}
            href={(card) => {
              const entry = byId.get(card.board_id);
              const slug = entry ? entry.ctx.slug() : (boardSlug(card.board_id) ?? card.board_id);
              return unifiedRowHref(slug, card.number, query(), base);
            }}
            open={(card) => {
              const entry = byId.get(card.board_id);
              if (entry !== undefined) openItem(entry, card.number, card.id);
            }}
            groupOf={(id) => {
              const entry = entryOf(id);
              if (entry === undefined) return undefined;
              entry.view.card(id);
              const card = entry.store.card(id);
              return card === undefined ? undefined : categoryOf(entry.store, card);
            }}
            footer={(group) => {
              const cat = categoryByName.get(group.id as Category);
              const col = (): ServerColumn | null => cat?.server() ?? null;
              const filterFailed = (): boolean => (cat?.filterError() ?? null) !== null || cat?.filterGroupError() !== undefined;
              const colFailed = (): boolean => col()?.failed ?? false;
              return (
                <>
                  <Show when={cat?.filterActive() && cat?.hasMore()}>
                    <Show when={filterFailed()}>
                      <span class="column-error" role="alert" data-testid="page-error">
                        Could not load more tasks.
                      </span>
                    </Show>
                    <Button size="sm" variant="ghost" class="list-more" busy={cat!.filterPaging()} onClick={() => cat!.loadMoreFilter(filterFailed())}>
                      {cat!.filterPaging() ? "Loading…" : filterFailed() ? "Retry" : "Load more"}
                    </Button>
                  </Show>
                  <Show when={!cat?.filterActive() && col() !== null && cat?.hasMore()}>
                    <Show when={colFailed()}>
                      <span class="column-error" role="alert" data-testid="page-error">
                        Could not load more tasks.
                      </span>
                    </Show>
                    <Button size="sm" variant="ghost" class="list-more" busy={col()!.loading} onClick={() => loadServerPage(group.id as Category, true)}>
                      {col()!.loading ? "Loading…" : colFailed() ? "Retry" : "Load more"}
                    </Button>
                  </Show>
                </>
              );
            }}
            onOrder={(order) => setListOrder(() => order)}
            item={() => {
              const current = open();
              return current === null ? null : `${current.entry.id} ${current.number}`;
            }}
            keyboard={() => layoutAvailable() && open() === null}
            fallbackToLayout
            onApi={(api) => { listApi = api; }}
            empty={
              <Show
                when={
                  filtering() &&
                  loading() === 0 &&
                  categories.every((cat) => cat.filterError() === null) &&
                  categories.every((cat) => !cat.hasMore() && cat.ids().length === 0 && !cat.filterLoading())
                }
              >
                <NoMatches
                  noun="task"
                  query={queryFilter() ? query().trim() : undefined}
                  label={labelName()}
                  pr={prFilter() ? prText().trim() : undefined}
                  stale={ownerActivity && staleMs() > 0 ? STALE_OPTIONS.find((option) => option.ms === staleMs())?.label : undefined}
                  onClear={clearFilters}
                />
              </Show>
            }
          />
        </Show>
      </main>
      <Show when={panelKey()} keyed>
        {(_key: string) => {
          const current = open();
          if (current === null) return null;
          const { entry, number } = current;
          return (
            <MultiBoardItemPanel
              client={props.client}
              identity={props.identity}
              entry={entry}
              stream={stream}
              state={panelState}
              number={number}
              mount={panelMount()}
              kind="task"
              slug={entry.ctx.slug}
              boardSlug={boardSlug}
              agents={agents}
              presence={props.presence}
              notify={notify}
              relocate={(to, number, toSlug) => {
                // Its board's panel here when the view has that board, else the board view (a board it does not list).
                const known = boardSlug(to);
                const hash = known !== undefined ? unifiedItemHash(known, number, base) : itemHash(toSlug ?? to, "task", number);
                relocate(hash);
              }}
              close={closeItem}
              layout={opener.layout()}
              walk={opener.walk}
              shown={opener.shown}
              expand={() => openItem(entry, number)}
              deleted={(ref) => {
                notify(`${ref} was deleted.`);
                closeItem();
              }}
              remount={() => setPanelMount((n) => n + 1)}
              onUnauthorized={props.onUnauthorized}
            />
          );
        }}
      </Show>
      <Show when={pendingDrop()}>
        {(pending) => (
          <DropMessage
            drop={pending().drop}
            readOnly={(pending().entry.view.board(), pending().entry.store.member === false)}
            join={selfJoinAllowed ? async () => {
              try {
                await pending().entry.controller.join();
              } catch (error) {
                if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
                else if (!(isApiError(error) && error.code === "forbidden")) notify("Could not join the board.");
              }
            } : undefined}
            cancel={() => setPendingDrop(null)}
            confirm={(message) => {
              const { entry, drop } = pending();
              setPendingDrop(null);
              send(entry, drop.task, drop.status, drop.label, message);
            }}
          />
        )}
      </Show>
      <Show when={paletteOpen()}>
        <Palette providers={paletteProviders} placeholder="Find a task or board" onClose={() => setPaletteOpen(false)} />
      </Show>
      {picker.menu()}
      {toast()}
      <div class="sr-only" aria-live="assertive">
        {redactText(announcement())}
      </div>
    </div>
  );
}

type StatusPage = { entry: Entry; id: string };

/** One workflow category's shared data, counts and server paging across Unified Board and List. */
interface UnifiedCategoryModel {
  category: Category;
  title: string;
  entries: () => readonly UnifiedEntry[];
  rowOrder: () => { rows: readonly string[] };
  ids: () => readonly string[];
  stats: () => { total: number; loaded: number; more: StatusPage[]; failed: StatusPage[] };
  hasMore: () => boolean;
  count: () => number | string;
  label: () => number | string;
  server: () => ServerColumn | null;
  filterActive: () => boolean;
  filterLoading: () => boolean;
  filterPaging: () => boolean;
  filterError: () => string | null;
  filterGroupError: () => string | undefined;
  loadMoreFilter: (retry: boolean) => void;
}

/** A windowed category column: the merged cards of every included board. */
function UnifiedColumn(props: {
  mine?: boolean;
  model: UnifiedCategoryModel;
  filtering: () => boolean;
  dragging: () => string | null;
  entryOf: (task: string) => Entry | undefined;
  loadMore: (manual: boolean) => void;
}): JSX.Element {
  const { model } = props;
  let scroll: HTMLDivElement | undefined;
  let heading!: HTMLHeadingElement;
  const [top, setTop] = createSignal(0);
  const [height, setHeight] = createSignal(800);
  const entryById = createMemo(() => new Map(model.entries().map((entry) => [entry.id, entry.board as Entry])));
  const { stats, count, hasMore } = model;
  const pageFailed = (): boolean => model.filterActive()
    ? model.filterError() !== null || model.filterGroupError() !== undefined
    : model.server()?.failed ?? stats().failed.length > 0;
  const pendingRetry = (entry: Entry, id: string): boolean =>
    entry.store.failures(id) > 0 && !entry.store.pageError(id) && !entry.store.isStale(id);
  const pageLoading = createMemo(() => {
    if (model.filterActive()) return model.filterPaging();
    return model.server()?.loading ?? stats().more.some(({ entry, id }) =>
      entry.store.isLoading(id) || (props.mine && pendingRetry(entry, id)));
  });
  const bindPager = (button: HTMLButtonElement): void => {
    createEffect(() => button.setAttribute("aria-busy", String(pageLoading())));
    onCleanup(() => {
      if (document.activeElement === button && !hasMore()) heading.focus({ preventScroll: true });
    });
  };
  const load = (retry: boolean): void => {
    if (model.filterActive()) {
      model.loadMoreFilter(retry);
      return;
    }
    if (model.server()) return props.loadMore(retry);
    for (const { entry, id } of retry ? stats().failed : stats().more) {
      if (!entry.store.isLoading(id)) void entry.controller.loadMore(id, retry);
    }
  };
  const [row, setRow] = createSignal(rowHeight());
  const range = createMemo(() => {
    const n = model.ids().length;
    const size = row();
    const start = Math.max(0, Math.floor(top() / size) - OVERSCAN);
    const end = Math.min(n, Math.ceil((top() + height()) / size) + OVERSCAN);
    return { start, end: Math.max(start, end) };
  });
  const pinned = createMemo(() => {
    const task = props.dragging();
    if (task === null) return -1;
    const index = model.ids().indexOf(task);
    const { start, end } = range();
    return index >= 0 && (index < start || index >= end) ? index : -1;
  });
  const visible = createMemo(() => {
    const { start, end } = range();
    const shown = model.ids();
    const slice = shown.slice(start, end);
    const extra = pinned();
    const pinnedId = extra >= 0 ? shown[extra] : undefined;
    return pinnedId === undefined ? slice : [...slice, pinnedId];
  });
  const rowOf = (i: number): number => {
    const { start, end } = range();
    return i >= end - start ? pinned() : start + i;
  };
  // Near the end, the next server page loads; in the fallback, each board
  // status in this category with more pages loads its next one.
  createEffect(() => {
    if (model.filterActive()) {
      const { end } = range();
      if (end + PREFETCH < model.ids().length) return;
      if (hasMore() && !pageFailed()) load(false);
      return;
    }
    const column = model.server();
    if (props.mine && !column) {
      for (const { entry, id } of stats().more) {
        if (pendingRetry(entry, id) && !entry.store.isLoading(id)) void entry.controller.loadMore(id);
      }
      return;
    }
    const { end } = range();
    if (end + PREFETCH < model.ids().length) return;
    if (props.mine && column && column.next !== null) return;
    if (!column || (hasMore() && !column.loading && !column.failed)) load(false);
  });
  onMount(() => {
    if (!scroll) return;
    const el = scroll;
    const measure = (): void => {
      setHeight(el.clientHeight || 800);
      setRow(rowHeight());
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    onCleanup(() => observer.disconnect());
  });
  /** The dragged card's board has no status in this category: it cannot be dropped here. */
  const refuses = (): boolean => {
    const task = props.dragging();
    if (task === null) return false;
    const entry = props.entryOf(task);
    return entry !== undefined && targetStatus(entry.store, model.category) === undefined;
  };
  return (
    <section
      class="column"
      classList={{ "no-drop": refuses() }}
      data-status={model.category}
      data-status-name={model.title}
      data-no-drop={refuses() ? "true" : undefined}
      aria-label={`${model.title}, ${count()} tasks`}
    >
      <header class="column-head">
        <StatusGlyph category={model.category} />
        <h2 class="column-name" ref={heading} tabindex={props.mine ? -1 : undefined}>{model.title}</h2>
        <span class="column-total" data-total={count()} data-shown={props.filtering() ? model.ids().length : undefined}>
          {model.label()}
        </span>
        <Show when={!props.mine && model.server() === null && hasMore() && !model.filterActive()}>
          {/* An older daemon: each board pages its own statuses, so the order covers what is loaded so far. */}
          <span class="column-partial muted" data-testid="column-partial" title="More load as you scroll; they take their place in the order">
            Ordered among {stats().loaded} loaded of {stats().total}
          </span>
        </Show>
      </header>
      <div class="column-scroll" data-scroll ref={scroll} onScroll={(e) => setTop(e.currentTarget.scrollTop)}>
        <div class="column-space" data-space style={{ height: `${(model.ids().length + (hasMore() ? 1 : 0)) * row()}px` }}>
          <For each={visible()}>
            {(task, i) => (
              <Show when={entryById().get(task)}>{(entry) => <Card id={task} top={rowOf(i()) * row()} ctx={entry().ctx} />}</Show>
            )}
          </For>
          <Show when={hasMore()}>
            <div class="column-more" style={{ transform: `translateY(${model.ids().length * row()}px)` }}>
              <Show when={pageFailed()} fallback={props.mine ? null : "Loading…"}>
                <span class="column-error" role="alert" data-testid="page-error">
                  Could not load more tasks.{" "}
                  <Show when={!props.mine}>
                    <button
                      type="button"
                      class="retry"
                      disabled={pageLoading()}
                      aria-disabled={pageLoading() ? true : undefined}
                      onClick={() => { if (!pageLoading()) load(true); }}
                    >
                      {pageLoading() ? "Loading…" : "Retry"}
                    </button>
                  </Show>
                </span>
              </Show>
              <Show when={props.mine}>
                <Button ref={bindPager} variant="ghost" size="sm" busy={pageLoading()} onClick={() => load(pageFailed())}>
                  {pageLoading() ? "Loading…" : pageFailed() ? "Retry" : "Load more"}
                </Button>
              </Show>
            </div>
          </Show>
          <Show when={model.ids().length === 0 && !hasMore() && !model.filterLoading() && model.filterError() === null}>
            <p class="column-empty muted">{props.filtering() ? "No matches" : "No tasks"}</p>
          </Show>
        </div>
      </div>
    </section>
  );
}

function BoardFilterMenu(props: {
  boards: () => readonly Entry[];
  chosen: () => readonly string[];
  summary: () => string;
  toggle: (id: string, on: boolean) => void;
  clear: () => void;
}): JSX.Element {
  const ALL = "all";
  const items = (): MenuItem[] => {
    const chosen = new Set(props.chosen());
    return [
      { id: ALL, label: "All boards", kind: "checkbox", checked: chosen.size === 0, testid: "board-filter-all", unfilteredOnly: true },
      ...props.boards().map((entry): MenuItem => {
        entry.view.board();
        const label = redactText(entry.store.board()?.name ?? entry.name);
        const slug = redactText(entry.ctx.slug());
        const count = `(${slug})`;
        return {
          id: entry.id,
          label,
          keywords: slug,
          kind: "checkbox",
          checked: chosen.has(entry.id),
          count,
          title: `${label} ${count}`,
          data: { board: redactText(entry.slug) },
          group: "boards",
        };
      }),
    ];
  };
  return (
    <div class="filter board-filter" data-testid="board-filter">
      <MenuButton
        triggerTestid="board-filter-toggle"
        layerTestid="board-filter-menu"
        variant="ghost"
        size="sm"
        label="Boards to show"
        items={items()}
        onSelect={(item) => {
          if (item.id === ALL) {
            if (!item.checked) props.clear();
          } else {
            props.toggle(item.id, item.checked !== true);
          }
        }}
      >
        <span>Boards</span> <strong>{props.summary()}</strong>
      </MenuButton>
    </div>
  );
}
