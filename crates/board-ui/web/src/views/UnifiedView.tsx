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
import { createEffect, createMemo, createResource, createSignal, For, onCleanup, onMount, Show, untrack, type JSX } from "solid-js";
import { relocate } from "../navGuard";
import { Button } from "../ui/Button";
import { errorCode, errorReason, isApiError, type ApiClient } from "../api/client";
import { EventStream, type ConnectionState } from "../api/sse";
import { cursorSeq, CROSS_BOARD_DEPENDENCIES_FEATURE, ITEM_DUE_FEATURE, ITEM_FIELDS_FEATURE, MENTIONS_FEATURE, OWNER_ACTIVITY_FEATURE, OWNER_GUARD_FEATURE, RELATIONS_FEATURE, BOARD_ROLES_FEATURE, UNIFIED_COLUMN_FEATURE, type BoardSummary, type EventEnvelope, type ItemCard, type StatusCategory } from "../api/types";
import { attachDnd } from "../dnd/dnd";
import { hasAttachments, hasDependencies, hasSubscriptionLevels } from "../features";
import { isStale, STALE_OPTIONS } from "../filters";
import { matchesPrFilter } from "../pullRequests";
import { parsePrFilter } from "../pullRequests";
import { hashQuery, itemHash, parseUnifiedRoute, unifiedItemHash, UNIFIED_HASH, withQuery } from "../route";
import type { KnownCard, PaletteKit, PaletteProvider } from "../search/providers";
import { SearchField } from "../ui/SearchField";
import { createViewSearch, modalOpen } from "../search/viewSearch";
import { registerShortcut } from "../ui/shortcuts";
import { itemOpener, type Openable } from "./itemOpener";
import { listAgents } from "../store/agents";
import { BoardController } from "../store/controller";
import { applyServerPage, CATEGORY_LABEL, categoryOf, newServerColumn, serverHasMore, statusesWithMore, statusNote, targetStatus, unifiedColumn, UNIFIED_CATEGORIES, type ServerColumn, type UnifiedBoard } from "../store/unified";
import { autoRetryDelay, PageQueue } from "../store/unifiedLoad";
import { allBoards } from "./BoardPicker";
import { MenuButton, type MenuItem } from "../ui/Menu";
import { Connection, DropMessage, type PendingDrop } from "./BoardView";
import { readSettings } from "../settings";
import { bridge, type View } from "./bridge";
import { Card } from "./Card";
import { minuteNow } from "./clock";
import { OVERSCAN, PREFETCH, ROW, type BoardCtx } from "./context";
import { InboxButton, type InboxUi } from "./Inbox";
import { lazyPanel } from "./lazy";
import { propertyPicker, propertyShortcuts } from "./properties";
import type { PresenceUi } from "./Presence";
import { hasPullRequests } from "./PullRequests";
import { SignedIn } from "./SignedIn";
import { Brand } from "./Topbar";
import { WaitingEntry, type WaitingUi } from "./Waiting";
import { waitingEntry, type Identity } from "../session";
import { redactText } from "../safeLinks";
import { replaceAddress, setHash } from "../egress";

const ItemPanel = lazyPanel(() => import("./ItemPanel").then((m) => m.ItemPanel), "the item");
const Palette = lazyPanel(() => import("../search/Palette").then((m) => m.Palette), "quick open");

/** Cards per server page: the board view's default per status. */
const SERVER_PAGE = 50;
/** The most boards one `get_unified_column` names; more, and it asks for every board. */
const MAX_NAMED_BOARDS = 200;

type Category = Exclude<StatusCategory, "unknown">;

/** Automatic retries of a former slug's `get_board` after a retryable failure, the first after this many ms (doubling). */
const ALIAS_RETRIES = 3;
const ALIAS_RETRY_MS = 1000;
/** Where the Board filter is remembered, per viewer (this browser). */
const BOARD_FILTER_KEY = "board.unified.boards";

function readBoardFilter(): string[] {
  try {
    const raw = localStorage.getItem(BOARD_FILTER_KEY);
    const parsed: unknown = raw === null ? [] : JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((id): id is string => typeof id === "string") : [];
  } catch {
    return [];
  }
}

function writeBoardFilter(ids: readonly string[]): void {
  try {
    localStorage.setItem(BOARD_FILTER_KEY, JSON.stringify(ids));
  } catch {
    // Storage may be unavailable (private mode): the filter is then not remembered.
  }
}

export interface UnifiedViewProps {
  client: ApiClient;
  /** Who the session is signed in as (`session.ts`). */
  identity: Identity;
  /** The item whose panel is open over the view, if any. */
  item: () => { slug: string; number: number } | null;
  inbox: InboxUi | null;
  presence: PresenceUi | null;
  waiting?: WaitingUi | null;
  onUnauthorized: () => void;
}

/** Loads the board list, then shows the view over it. */
export function UnifiedView(props: UnifiedViewProps): JSX.Element {
  const [boards] = createResource(async () => {
    try {
      return await allBoards(props.client);
    } catch (e) {
      if (isApiError(e) && e.code === "unauthorized") props.onUnauthorized();
      throw e;
    }
  });
  return (
    <Show when={!boards.error} fallback={<p class="notice error">Could not load boards.</p>}>
      <Show when={boards()} keyed fallback={<p class="muted unified-loading">Loading…</p>}>
        {/* Props passed one by one: a spread would pull Solid's mergeProps into the entry. */}
        {(list) => (
          <Unified
            client={props.client}
            identity={props.identity}
            item={props.item}
            inbox={props.inbox}
            presence={props.presence}
            waiting={props.waiting}
            onUnauthorized={props.onUnauthorized}
            boards={list}
          />
        )}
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

function Unified(props: UnifiedViewProps & { boards: readonly BoardSummary[] }): JSX.Element {
  const manifest = props.client.manifest;
  const roles = manifest?.features.includes(BOARD_ROLES_FEATURE) ?? false;
  const prFeature = hasPullRequests(manifest);
  const ownerActivity = manifest?.features.includes(OWNER_ACTIVITY_FEATURE) ?? false;
  const serverOrder = manifest?.features.includes(UNIFIED_COLUMN_FEATURE) ?? false;
  const [dragging, setDragging] = createSignal<string | null>(null);
  const [conn, setConn] = createSignal<ConnectionState>("connecting");
  const [toast, setToast] = createSignal<string | null>(null);
  const [announcement, setAnnouncement] = createSignal("");
  const [failed, setFailed] = createSignal<readonly string[]>([]);
  let toastTimer: ReturnType<typeof setTimeout> | undefined;
  const notify = (text: string): void => {
    // Scanned when it is added (gate 2): the toast's text, its live region and any copy of it.
    setToast(redactText(text));
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => setToast(null), 5000);
  };
  const picker = propertyPicker(notify, () => props.onUnauthorized(), (category) => columnOf.get(category as StatusCategory)?.() ?? []);

  // Filters: the Board filter (remembered), then the board view's label, PR and stale filters.
  const [chosen, setChosen] = createSignal<readonly string[]>(readBoardFilter());
  const [labelName, setLabelName] = createSignal("");
  const [prText, setPrText] = createSignal("");
  const [staleMs, setStaleMs] = createSignal(0);
  const prFilter = createMemo(() => (prFeature ? parsePrFilter(prText()) : null));
  /** The omni-search's text: filters every column in place, kept in the address as `?q=`. */
  const { query, setQuery, queryFilter, notice: searchNotice } = createViewSearch();
  const [paletteOpen, setPaletteOpen] = createSignal(false);
  let searchField: HTMLInputElement | undefined;
  const filtering = (): boolean => labelName() !== "" || prFilter() !== null || staleMs() > 0 || query().trim() !== "";

  const slugById = new Map(props.boards.map((b) => [b.id, b.slug]));
  const entries: Entry[] = props.boards.map((summary, order) => {
    const controller = new BoardController(props.client.rpc, summary.id, { kind: "task", self: props.client.agent?.id ?? null, roles });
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
    const slug = (): string => {
      view.board();
      return controller.store.board()?.slug ?? summary.slug;
    };
    entry.ctx = {
      controller,
      store: controller.store,
      view,
      kind: "task",
      presence: props.presence,
      slug,
      boardSlug: (id) => slugById.get(id),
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
    };
    return entry;
  });
  const byId = new Map(entries.map((entry) => [entry.id, entry]));
  onCleanup(propertyShortcuts(picker, (id) => entries.find((entry) => entry.store.card(id) !== undefined)?.ctx));
  // A board's current slug wins over another board's original one (renames
  // can hand one board's old slug to another), and a board that still exists
  // over a deleted one (which keeps its last slug).
  const bySlug = (slug: string): Entry | undefined => {
    const live = entries.filter((entry) => !entry.store.boardDeleted);
    return (
      live.find((entry) => entry.ctx.slug() === slug) ??
      live.find((entry) => entry.slug === slug) ??
      entries.find((entry) => entry.ctx.slug() === slug || entry.slug === slug)
    );
  };
  /** `bySlug`, else a former slug already resolved (`aliases`, below). */
  const bySlugOrAlias = (slug: string): Entry | undefined => {
    const alias = aliases().get(slug);
    return bySlug(slug) ?? (alias === undefined ? undefined : byId.get(alias));
  };
  /** The boards the Board filter keeps (all of them while it chooses none). */
  const included = createMemo((): Entry[] => {
    const ids = new Set(chosen());
    return entries.filter((entry) => {
      entry.view.board();
      // A deleted board leaves the view (the notice below names it).
      return !entry.store.boardDeleted && (ids.size === 0 || ids.has(entry.id));
    });
  });
  const listed = createMemo(() =>
    entries.filter((entry) => {
      entry.view.board();
      return !entry.store.boardDeleted;
    }),
  );
  const deletedBoards = createMemo(() =>
    entries.filter((entry) => {
      entry.view.board();
      return entry.store.boardDeleted;
    }).map((entry) => entry.name),
  );
  const toggleBoard = (id: string, on: boolean): void => {
    const next = new Set(chosen());
    if (on) next.add(id);
    else next.delete(id);
    const ids = entries.map((entry) => entry.id).filter((entryId) => next.has(entryId));
    setChosen(ids);
    writeBoardFilter(ids);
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
  const matches = (board: UnifiedBoard, card: ItemCard): boolean => {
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
  let stream: EventStream | null = null;
  const taps = new Set<(event: EventEnvelope) => void>();
  /** Open item panels' reload callbacks, by their board: a board's reload reloads only its own panels. */
  const reloads = new Map<Entry, Set<() => void>>();
  // Where the stream resumes: its own position (every board it carries is
  // current up to it), or older when a board loaded or reloaded since it
  // opened, from that board's snapshot cursor. Snapshot cursors never move
  // forward, so resuming from them alone would replay every board's events
  // since the view opened on each restart.
  let position: string | null = null;
  /** Boards loaded or reloaded since the stream last opened. */
  const fresh = new Set<Entry>();
  /** Boards reset by a stream reset, waiting for their new snapshot: their cursors are invalid. */
  const awaiting = new Set<Entry>();
  const startStream = (): void => {
    if (stream !== null) position = stream.resumePoint;
    stream?.close();
    stream = null;
    const live = entries.filter(
      (entry) => !entry.controller.isDisposed && !entry.store.boardDeleted && entry.store.cursor !== null && !awaiting.has(entry),
    );
    let after = position;
    for (const entry of live) {
      const cursor = entry.store.cursor;
      if (cursor !== null && (after === null || (fresh.has(entry) && cursorSeq(cursor) < cursorSeq(after)))) after = cursor;
    }
    fresh.clear();
    if (live.length === 0 || after === null) return;
    position = after;
    const boards = live.map((entry) => entry.id);
    const query = boards.map((id) => `board=${encodeURIComponent(id)}`).join("&");
    const presenceStream = props.presence !== null && props.inbox === null;
    stream = new EventStream({
      token: props.client.token,
      path: `/api/v1/events?${query}`,
      after,
      poll: (after, limit, signal) => props.client.rpc("events_after", { after, boards, limit, budgeted: true }, signal),
      presence: presenceStream,
      handlers: {
        ...(presenceStream && props.presence !== null ? props.presence.handlers : {}),
        connected: () => {
          if (presenceStream) props.presence?.handlers.connected();
          props.client.onStreamConnected?.();
        },
        event: (envelope) => {
          const entry = envelope.board === undefined ? undefined : byId.get(envelope.board);
          if (entry !== undefined) entry.controller.applyEvent(envelope);
          if (entry !== undefined) serverEvent(entry, envelope);
          props.waiting?.applyBoardEvent(envelope);
          for (const tap of taps) {
            try { tap(envelope); } catch { /* A panel cannot interrupt the stream. */ }
          }
        },
        reset: () => {
          // The position is invalid now, and so is every board's cursor
          // until its new snapshot lands; each reload restarts the stream
          // with the boards reloaded so far.
          stream?.close();
          stream = null;
          position = null;
          fresh.clear();
          for (const entry of entries) {
            awaiting.add(entry);
            void entry.controller.reset().catch(() => undefined);
          }
        },
        state: setConn,
        unauthorized: props.onUnauthorized,
      },
    });
  };
  // Each board's load (and later reload: a reset, an overflow) restarts the
  // stream from the oldest loaded cursor, so live updates start with the
  // first board loaded and a slow or failing board holds up no other; a board
  // that loads later, from an older cursor, gets its events replayed.
  let restartQueued = false;
  const [loading, setLoading] = createSignal(entries.length);
  for (const entry of entries) {
    let first = true;
    const off = entry.controller.onReloaded(() => {
      awaiting.delete(entry);
      fresh.add(entry);
      if (first) {
        first = false;
        setLoading((n) => n - 1);
      } else {
        for (const reload of reloads.get(entry) ?? []) reload();
        void props.waiting?.feed.load();
        // The board's store was replaced: the cards its pages held are gone.
        queueServerReset();
      }
      if (restartQueued) return;
      restartQueued = true;
      queueMicrotask(() => {
        restartQueued = false;
        startStream();
      });
    });
    onCleanup(off);
    void entry.controller.load().catch((error: unknown) => {
      if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
      else setFailed((names) => [...names, entry.name]);
    });
  }
  onCleanup(() => {
    stream?.close();
    for (const entry of entries) entry.controller.dispose();
    clearTimeout(toastTimer);
  });

  // The daemon's cross-board order (feature `board.unified_column`): each
  // column's server pages, once every board has loaded (a board's first
  // snapshot would replace the cards a page handed it).
  const server = new Map<Category, ServerColumn>(UNIFIED_CATEGORIES.map((category) => [category, newServerColumn()]));
  const [serverTick, setServerTick] = createSignal(0, { equals: false });
  const boardsReady = (): boolean => loading() - failed().length <= 0;
  /** Whether a column is on the screen now. Without a layout (a unit test), every column is. */
  const columnVisible = (category: string): boolean => {
    const column = root?.querySelector(`[data-status="${category}"]`);
    if (root === undefined || column === null || column === undefined) return true;
    const area = root.getBoundingClientRect();
    const box = column.getBoundingClientRect();
    const left = Math.max(area.left, 0);
    const right = Math.min(area.right, window.innerWidth);
    return box.width === 0 || (box.right > left && box.left < right);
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
    if (column === undefined || !serverOrder || !boardsReady() || column.loading || !serverHasMore(column)) return;
    if (column.failed && !manual) return;
    const shown = included();
    if (shown.length === 0) {
      // No board to show: nothing more to load (the next page, if any, was another selection's).
      column.through = undefined;
      column.next = undefined;
      setServerTick(0);
      return;
    }
    const generation = column.generation;
    column.loading = true;
    column.failed = false;
    setServerTick(0);
    const shownIds = new Set(shown.map((entry) => entry.id));
    // Every board, unless the Board filter picks some (and not too many to name).
    const boards = chosen().length === 0 || shown.length > MAX_NAMED_BOARDS ? undefined : shown.map((entry) => entry.id);
    const params = { category, ...(boards === undefined ? {} : { boards }), limit: SERVER_PAGE, ...(column.next === undefined ? {} : { after: column.next }) };
    /** The column, while this request is still its current one. */
    const current = (): ServerColumn | undefined => {
      const now = server.get(category);
      return now !== undefined && now.generation === generation && !closed ? now : undefined;
    };
    const send = (attempt: number): void =>
      pageQueue.add({
        category,
        first: column.through === null,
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
                return entry !== undefined && shownIds.has(id) && !entry.store.boardDeleted ? entry : undefined;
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
  /** Drops every column's pages and loads each first page again. */
  const resetServer = (): void => {
    if (!serverOrder) return;
    for (const category of UNIFIED_CATEGORIES) {
      server.set(category, newServerColumn((server.get(category)?.generation ?? 0) + 1));
    }
    setServerTick(0);
    for (const category of UNIFIED_CATEGORIES) loadServerPage(category, false);
  };
  let resetQueued = false;
  const queueServerReset = (): void => {
    if (resetQueued || !serverOrder) return;
    resetQueued = true;
    queueMicrotask(() => {
      resetQueued = false;
      resetServer();
    });
  };
  // Once every board has loaded, and again for another Board filter.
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
          server.set(status.category, newServerColumn(column.generation + 1));
          setServerTick(0);
          queueMicrotask(() => loadServerPage(status.category as Category, false));
        }
      }
    } else if (envelope.kind === "board_updated") {
      // A renamed board moves in the order.
      const fields = Array.isArray(data.fields) ? data.fields : undefined;
      if (fields === undefined || fields.includes("slug")) queueServerReset();
    }
  };

  // The columns.
  const columnOf = new Map<StatusCategory, () => readonly string[]>();
  const entryOf = (task: string): Entry | undefined => {
    for (const entry of entries) if (entry.store.card(task) !== undefined) return entry;
    return undefined;
  };

  const move = (entry: Entry, task: string, category: StatusCategory): void => {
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
    if (readSettings().dropMessage) {
      setPendingDrop({ entry, drop: { task, status: target.id, position: "bottom", label, to: target.name } });
      return;
    }
    send(entry, task, target.id, label);
  };
  const send = (entry: Entry, task: string, status: string, label: string, message?: string): void => {
    void entry.controller.move(task, status, "bottom", message).then((result) => {
      if (result.ok || entry.controller.isDisposed) return;
      if (result.notMember) notify(`Join board ${entry.ctx.slug()} to move ${label}.`);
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

  /** A task of this view, as the opener takes it (a click or Enter: the page; `Space`: the peek). */
  const openable = (entry: Entry, number: number): Openable => ({
    key: `${entry.id} ${number}`,
    go: () => {
      setHash(withQuery(unifiedItemHash(entry.ctx.slug(), number), query()));
    },
  });
  const openItem = (entry: Entry, number: number): void => opener.open(openable(entry, number));
  const closeItem = (): void => {
    if (props.item() !== null) setHash(withQuery(UNIFIED_HASH, query()));
  };
  const pageOpen = (): boolean => opener.pageOpen();
  // `/` goes to the search field; ⌘K / Ctrl+K opens quick open (also from a field).
  onCleanup(registerShortcut({ id: "search.focus", key: "/", scope: "board", label: "Search", when: () => !pageOpen(), run: () => searchField?.focus() }));
  onCleanup(registerShortcut({ id: "search.open", key: "Mod+k", scope: "global", label: "Quick open", whileTyping: true, when: () => pendingDrop() === null && !modalOpen(), run: () => setPaletteOpen(true) }));
  /** What quick open lists: every shown board's loaded cards (fuzzy), then the daemon's title search across boards. */
  const paletteProviders = ({ loadedCards, titleSearch }: PaletteKit): PaletteProvider[] => {
    const slugOf = (board: string): string | undefined => byId.get(board)?.ctx.slug() ?? slugById.get(board);
    const describe = (card: ItemCard, slug?: string): { detail: string; open: () => void } => {
      const entry = byId.get(card.board_id);
      const cardSlug = slug ?? slugOf(card.board_id) ?? card.board_id;
      const status = entry?.store.status(card.status_id)?.name ?? (card.status_category === undefined ? "" : (CATEGORY_LABEL[card.status_category as keyof typeof CATEGORY_LABEL] ?? ""));
      return {
        detail: status === "" ? `${cardSlug}#${card.number}` : `${cardSlug}#${card.number} · ${status}`,
        // A board this view has (shown or not) opens the item's page here, through the
        // opener (also when it is open as the peek); another (created since the view
        // loaded) opens it on its own board.
        open: () => {
          if (entry !== undefined) openItem(entry, card.number);
          else setHash(itemHash(cardSlug, "task", card.number));
        },
      };
    };
    const known = function* (): Iterable<KnownCard> {
      for (const entry of included()) {
        for (const status of entry.store.statuses()) {
          for (const id of entry.store.heldIds(status.id)) {
            const card = entry.store.card(id);
            if (card === undefined) continue;
            yield { card, slug: slugOfBoard(entry), labelName: labelNameOn(entry), ...describe(card) };
          }
        }
      }
    };
    const server = titleSearch("daemon", props.client, { kind: "task", slugOf, describe });
    return server === null ? [loadedCards("unified", known)] : [loadedCards("unified", known), server];
  };

  let root: HTMLElement | undefined;
  let suppressClick = false;
  onMount(() => {
    if (!root) return;
    const detach = attachDnd({
      root,
      row: ROW,
      ids: (category) => columnOf.get(category as StatusCategory)?.() ?? [],
      statuses: () => UNIFIED_CATEGORIES,
      canDrag: (task) => {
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
    const cardAt = (target: EventTarget | null): { entry: Entry; number: number } | undefined => {
      if (!(target instanceof Element) || target.closest("a, button, input, textarea, select")) return undefined;
      const id = target.closest<HTMLElement>("[data-task]")?.dataset.task;
      const entry = id === undefined ? undefined : entryOf(id);
      const card = id === undefined ? undefined : entry?.store.card(id);
      return entry && card ? { entry, number: card.number } : undefined;
    };
    const onClick = (e: MouseEvent): void => {
      if (suppressClick || e.button !== 0) return;
      const hit = cardAt(e.target);
      if (hit) openItem(hit.entry, hit.number);
    };
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== "Enter" || dragging() !== null) return;
      const hit = e.target instanceof HTMLElement && e.target.dataset.task !== undefined ? cardAt(e.target) : undefined;
      if (!hit) return;
      e.preventDefault();
      openItem(hit.entry, hit.number);
    };
    root.addEventListener("click", onClick);
    root.addEventListener("keydown", onKey);
    onCleanup(() => {
      detach();
      root?.removeEventListener("click", onClick);
      root?.removeEventListener("keydown", onKey);
    });
  });

  // A link naming a slug no loaded board has now (a former slug the daemon
  // keeps as an alias, `board.slug_aliases`) is resolved with `get_board`,
  // which follows aliases, to one of these boards by id. A board's current
  // slug always wins: only an unmatched slug is resolved. A slug that is not
  // found (no alias) or not readable opens nothing; any other failure frees
  // the slug for the next open of the link, and a retryable one also retries
  // on its own a few times, with backoff, while the link stays open.
  const [aliases, setAliases] = createSignal<ReadonlyMap<string, string>>(new Map());
  /** Slugs with a read in flight, or known to resolve to nothing. */
  const resolving = new Set<string>();
  const failures = new Map<string, number>();
  const [retry, setRetry] = createSignal(0);
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(retryTimer));
  createEffect(() => {
    retry();
    const item = props.item();
    if (item === null || bySlug(item.slug) !== undefined || aliases().has(item.slug) || resolving.has(item.slug)) return;
    const slug = item.slug;
    resolving.add(slug);
    props.client.rpc("get_board", { board: slug }).then(
      (info) => {
        failures.delete(slug);
        if (byId.has(info.board.id)) setAliases((held) => new Map(held).set(slug, info.board.id));
      },
      (error: unknown) => {
        const code = errorCode(error);
        // No such board, or not this agent's to read: stays resolved to nothing.
        if (code === "not_found" || code === "forbidden" || code === "unauthorized") return;
        resolving.delete(slug);
        const count = (failures.get(slug) ?? 0) + 1;
        failures.set(slug, count);
        // A request that never got an answer (no ApiError) is worth retrying too.
        const retryable = !isApiError(error) || error.retryable;
        if (retryable && count <= ALIAS_RETRIES) {
          clearTimeout(retryTimer);
          retryTimer = setTimeout(() => setRetry((n) => n + 1), ALIAS_RETRY_MS * 2 ** (count - 1));
        }
      },
    );
  });
  // The open item's board, and what its panel needs.
  const open = createMemo(() => {
    const item = props.item();
    if (item === null) return null;
    const entry = bySlugOrAlias(item.slug);
    return entry === undefined ? null : { entry, number: item.number };
  });
  const opener = itemOpener({
    root: () => root,
    openKey: () => {
      const current = open();
      return current === null ? null : `${current.entry.id} ${current.number}`;
    },
    card: (id) => {
      const entry = entryOf(id);
      const card = entry?.store.card(id);
      return entry === undefined || card === undefined ? undefined : openable(entry, card.number);
    },
    order: function* () {
      for (const category of UNIFIED_CATEGORIES) yield* columnOf.get(category)?.() ?? [];
    },
    close: () => closeItem(),
    busy: () => pendingDrop() !== null || modalOpen(),
  });
  // The address names the board's current slug (an alias resolved, or a
  // rename seen live), without a new history entry or a re-route.
  createEffect(() => {
    const current = open();
    if (current === null) return;
    const shown = parseUnifiedRoute(location.hash)?.item;
    if (shown === undefined || shown.number !== current.number || bySlugOrAlias(shown.slug) !== current.entry) return;
    // The search the address carries wins (Back or Forward to it); typing never re-runs this.
    const q = untrack(() => (location.hash.includes("?") ? hashQuery(location.hash) : query()));
    const hash = withQuery(unifiedItemHash(current.entry.ctx.slug(), current.number), q);
    if (location.hash !== hash) replaceAddress(history.state, location.search + hash);
  });
  const [agentsWanted, setAgentsWanted] = createSignal(false);
  createEffect(() => {
    if (open() !== null) setAgentsWanted(true);
  });
  const [agents] = createResource(agentsWanted, (wanted) => (wanted ? listAgents(props.client.rpc).catch(() => []) : []));
  const [panelMount, setPanelMount] = createSignal(0);
  /** Remounts the panel on another item, or when it asks for a fresh mount. */
  const panelKey = (): string | undefined => {
    const current = open();
    return current === null ? undefined : `${current.entry.id} ${current.number} ${panelMount()}`;
  };
  const [joining, setJoining] = createSignal(false);
  const attachmentTransport = hasAttachments(manifest)
    ? { upload: props.client.uploadAttachment.bind(props.client), download: props.client.downloadAttachment.bind(props.client) }
    : undefined;

  return (
    <div class="app">
      <header class="topbar">
        <Brand />
        <span class="crumb-sep" aria-hidden="true">
          /
        </span>
        <h1 class="board-name">Unified</h1>
        <span class="board-slug">{`${entries.length} ${entries.length === 1 ? "board" : "boards"}`}</span>
        <span class="spacer" />
        <WaitingEntry waiting={props.waiting} identity={props.identity} manifest={props.client.manifest} />
        <Show when={props.inbox}>{(inbox) => <InboxButton inbox={inbox()} />}</Show>
        <SignedIn agent={props.client.agent} identity={props.identity} />
        <Connection state={conn()} />
      </header>
      <div class="toolbar" inert={pageOpen()}>
        <div class="board-search">
          <SearchField label="Search tasks" placeholder="Search tasks" shortcut="/" value={query()} onInput={setQuery} onEnter={() => setPaletteOpen(true)} testid="board-search" ref={(el) => (searchField = el)} />
        </div>
        {searchNotice()}
        <BoardFilter
          boards={listed}
          chosen={chosen}
          summary={() => (chosen().length === 0 ? "All" : `${included().length} of ${listed().length}`)}
          toggle={toggleBoard}
          clear={() => {
            setChosen([]);
            writeBoardFilter([]);
          }}
        />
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
          <Button variant="secondary" size="sm" testid="clear-filters" onClick={() => {
              setQuery("");
              setLabelName("");
              setPrText("");
              setStaleMs(0);
            }}>
            Clear filters
          </Button>
        </Show>
      </div>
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
      <Show when={loading() - failed().length > 0}>
        <p class="muted unified-loading" role="status" data-testid="unified-loading">
          Loading {loading() - failed().length} of {entries.length} boards…
        </p>
      </Show>
      <main ref={root} class="board unified" data-testid="unified" data-kind="task" data-boards={included().length} inert={pageOpen()}>
        <For each={UNIFIED_CATEGORIES}>
          {(category) => (
            <UnifiedColumn
              category={category}
              server={() => {
                serverTick();
                return serverOrder ? (server.get(category) ?? null) : null;
              }}
              loadMore={(manual) => loadServerPage(category, manual)}
              boards={included}
              matches={matches}
              filtering={filtering}
              dragging={dragging}
              entryOf={entryOf}
              register={(ids) => columnOf.set(category, ids)}
            />
          )}
        </For>
      </main>
      <Show when={panelKey()} keyed>
        {(_key: string) => {
          const current = open();
          if (current === null) return null;
          const { entry, number } = current;
          const member = createMemo(() => {
            entry.view.board();
            return entry.store.member;
          });
          const admin = createMemo(() => {
            entry.view.board();
            return entry.store.admin;
          });
          return (
            <ItemPanel
              number={number}
              mount={panelMount()}
              boardId={entry.id}
              slug={entry.ctx.slug}
              estimateScale={() => {
                entry.view.board();
                return entry.store.board()?.estimate_scale;
              }}
              due={props.client.manifest?.features.includes(ITEM_DUE_FEATURE) ?? false}
              kind="task"
              rpc={props.client.rpc}
              self={props.client.agent?.id ?? null}
              member={member}
              membershipMark={() => entry.store.membershipMark}
              refusedNotMember={(mark) => entry.controller.refusedNotMember(mark)}
              admin={admin}
              refusedNotAdmin={(mark) => entry.controller.refusedNotAdmin(mark)}
              pullRequests={prFeature}
              dependencies={hasDependencies(manifest)}
              fields={manifest?.features.includes(ITEM_FIELDS_FEATURE) ?? false}
              subscriptionLevels={hasSubscriptionLevels(manifest)}
              waiting={waitingEntry(props.identity, manifest?.features ?? null) !== "hidden"}
              account={props.identity}
              ownerGuard={manifest?.features.includes(OWNER_GUARD_FEATURE) ?? false}
              mentions={manifest?.features.includes(MENTIONS_FEATURE) ?? false}
              relations={manifest?.features.includes(RELATIONS_FEATURE) ?? false}
              crossBoardDependencies={manifest?.features.includes(CROSS_BOARD_DEPENDENCIES_FEATURE) ?? false}
              boardSlug={(id) => slugById.get(id)}
              features={manifest?.features}
              attachmentQuota={manifest?.limits?.attachment_board_quota_bytes}
              relocate={(to, number, toSlug) => {
                // Its board's panel here when the view has that board, else the board view (a board it does not list).
                const known = slugById.get(to);
                const hash = known !== undefined ? unifiedItemHash(known, number) : itemHash(toSlug ?? to, "task", number);
                relocate(hash);
              }}
              onMoved={(fn) => entry.controller.onMoved(fn)}
              attachments={attachmentTransport}
              join={() => {
                if (joining()) return;
                setJoining(true);
                entry.controller.join().then(
                  () => setJoining(false),
                  (e: unknown) => {
                    setJoining(false);
                    if (isApiError(e) && e.code === "unauthorized") props.onUnauthorized();
                    else if (!(isApiError(e) && e.code === "forbidden")) notify(`Could not join board ${entry.ctx.slug()}: ${e instanceof Error ? e.message : "error"}`);
                  },
                );
              }}
              joining={joining}
              label={(id) => entry.store.label(id)}
              labelsTick={() => entry.view.labels()}
              labelCatalog={() => entry.store.labels()}
              agents={agents}
              presence={props.presence}
              tap={(fn) => {
                taps.add(fn);
                return () => taps.delete(fn);
              }}
              onReload={(fn) => {
                let own = reloads.get(entry);
                if (own === undefined) reloads.set(entry, (own = new Set()));
                own.add(fn);
                return () => own.delete(fn);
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
        <Palette providers={paletteProviders} placeholder="Find a task" onClose={() => setPaletteOpen(false)} />
      </Show>
      {picker.menu()}
      <Show when={toast()}>
        {(text) => (
          <div class="toast" role="alert" data-testid="toast">
            {redactText(text())}
          </div>
        )}
      </Show>
      <div class="sr-only" aria-live="assertive">
        {redactText(announcement())}
      </div>
    </div>
  );
}

/** A windowed category column: the merged cards of every included board. */
function UnifiedColumn(props: {
  category: Exclude<StatusCategory, "unknown">;
  /** The column's server pages; null when the daemon cannot order across boards. */
  server: () => ServerColumn | null;
  /** Loads the next server page (`manual`: a retry after a failure). */
  loadMore: (manual: boolean) => void;
  boards: () => Entry[];
  matches: (board: UnifiedBoard, card: ItemCard) => boolean;
  filtering: () => boolean;
  dragging: () => string | null;
  entryOf: (task: string) => Entry | undefined;
  register: (ids: () => readonly string[]) => void;
}): JSX.Element {
  let scroll: HTMLDivElement | undefined;
  const [top, setTop] = createSignal(0);
  const [height, setHeight] = createSignal(800);
  // Every loaded (or, in the server order, held) card is tracked: a priority
  // change reorders the column, a label change refilters it.
  const entries = createMemo(() => {
    const server = props.server();
    for (const board of props.boards()) {
      board.view.board();
      // The label filter matches by name: a renamed label re-runs it.
      board.view.labels();
      for (const status of board.store.statuses()) {
        board.view.column(status.id);
        const ids = server === null ? board.store.columnIds(status.id) : board.store.heldIds(status.id);
        for (const id of ids) board.view.card(id);
      }
    }
    return unifiedColumn(props.boards(), props.category, props.matches, server === null ? { kind: "loaded" } : { kind: "server", through: server.through });
  }, undefined, { equals: false });
  const ids = createMemo(() => entries().map((entry) => entry.id), undefined, { equals: false });
  props.register(ids);
  const entryById = createMemo(() => new Map(entries().map((entry) => [entry.id, entry.board as Entry])));
  /** The category's loaded cards, filtered or not. */
  const loaded = (): number => {
    let sum = 0;
    for (const board of props.boards()) {
      board.view.board();
      for (const status of board.store.statuses()) {
        if (status.category !== props.category) continue;
        board.view.column(status.id);
        sum += board.store.columnIds(status.id).length;
      }
    }
    return sum;
  };
  const total = (): number => {
    let sum = 0;
    for (const board of props.boards()) {
      board.view.board();
      for (const status of board.store.statuses()) {
        if (status.category !== props.category) continue;
        board.view.column(status.id);
        sum += board.store.total(status.id);
      }
    }
    return sum;
  };
  /** Whether more cards load as the column scrolls. */
  const hasMore = (): boolean => {
    const server = props.server();
    return server === null ? more().length > 0 : serverHasMore(server);
  };
  /** A next page failed (after the board view's retries, in the fallback). */
  const pageFailed = (): boolean => {
    const server = props.server();
    return server === null ? failedPages().length > 0 : server.failed;
  };
  const more = (): Array<{ board: UnifiedBoard; status: { id: string } }> => {
    for (const board of props.boards()) {
      board.view.board();
      for (const status of board.store.statuses()) board.view.column(status.id);
    }
    return statusesWithMore(props.boards(), props.category);
  };
  /** Board statuses in this category whose next page failed (the board view's error state, after its retries). */
  const failedPages = (): Array<{ entry: Entry; status: string }> => {
    const out: Array<{ entry: Entry; status: string }> = [];
    for (const board of props.boards()) {
      board.view.board();
      for (const status of board.store.statuses()) {
        if (status.category !== props.category) continue;
        board.view.column(status.id);
        if (board.store.pageError(status.id)) out.push({ entry: board, status: status.id });
      }
    }
    return out;
  };
  const range = createMemo(() => {
    const n = ids().length;
    const start = Math.max(0, Math.floor(top() / ROW) - OVERSCAN);
    const end = Math.min(n, Math.ceil((top() + height()) / ROW) + OVERSCAN);
    return { start, end: Math.max(start, end) };
  });
  const pinned = createMemo(() => {
    const task = props.dragging();
    if (task === null) return -1;
    const index = ids().indexOf(task);
    const { start, end } = range();
    return index >= 0 && (index < start || index >= end) ? index : -1;
  });
  const visible = createMemo(() => {
    const { start, end } = range();
    const shown = ids();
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
    const { end } = range();
    if (end + PREFETCH < ids().length) return;
    const server = props.server();
    if (server !== null) {
      if (serverHasMore(server) && !server.loading && !server.failed) props.loadMore(false);
      return;
    }
    for (const { board, status } of more()) {
      const entry = board as Entry;
      if (!entry.store.isLoading(status.id)) void entry.controller.loadMore(status.id);
    }
  });
  onMount(() => {
    if (!scroll) return;
    const el = scroll;
    setHeight(el.clientHeight || 800);
    const observer = new ResizeObserver(() => setHeight(el.clientHeight));
    observer.observe(el);
    onCleanup(() => observer.disconnect());
  });
  /** The dragged card's board has no status in this category: it cannot be dropped here. */
  const refuses = (): boolean => {
    const task = props.dragging();
    if (task === null) return false;
    const entry = props.entryOf(task);
    return entry !== undefined && targetStatus(entry.store, props.category) === undefined;
  };
  const title = CATEGORY_LABEL[props.category];
  return (
    <section
      class={`column cat-${props.category}`}
      classList={{ "no-drop": refuses() }}
      data-status={props.category}
      data-status-name={title}
      data-no-drop={refuses() ? "true" : undefined}
      aria-label={`${title}, ${total()} tasks`}
    >
      <header class="column-head">
        <span class="column-dot" aria-hidden="true" />
        <h2 class="column-name">{title}</h2>
        <span class="column-total" data-total={total()} data-shown={props.filtering() ? ids().length : undefined}>
          {props.filtering() ? `${ids().length}/${total()}` : total()}
        </span>
        <Show when={props.server() === null && more().length > 0}>
          {/* An older daemon: each board pages its own statuses, so the order covers what is loaded so far. */}
          <span class="column-partial muted" data-testid="column-partial" title="More load as you scroll; they take their place in the order">
            Ordered among {loaded()} loaded of {total()}
          </span>
        </Show>
      </header>
      <div class="column-scroll" data-scroll ref={scroll} onScroll={(e) => setTop(e.currentTarget.scrollTop)}>
        <div class="column-space" data-space style={{ height: `${(ids().length + (hasMore() ? 1 : 0)) * ROW}px` }}>
          <For each={visible()}>
            {(task, i) => (
              <Show when={entryById().get(task)}>{(entry) => <Card id={task} top={rowOf(i()) * ROW} ctx={entry().ctx} />}</Show>
            )}
          </For>
          <Show when={hasMore()}>
            <div class="column-more" style={{ transform: `translateY(${ids().length * ROW}px)` }}>
              <Show when={pageFailed()} fallback="Loading…">
                <span class="column-error" role="alert" data-testid="page-error">
                  Could not load more tasks.{" "}
                  <button
                    type="button"
                    class="retry"
                    onClick={() => {
                      if (props.server() !== null) props.loadMore(true);
                      else for (const { entry, status } of failedPages()) void entry.controller.loadMore(status, true);
                    }}
                  >
                    Retry
                  </button>
                </span>
              </Show>
            </div>
          </Show>
          <Show when={ids().length === 0 && !hasMore()}>
            <p class="column-empty muted">{props.filtering() ? "No matches" : "No tasks"}</p>
          </Show>
        </div>
      </div>
    </section>
  );
}

/**
 * The unified view's Board filter: a menu button over a checkbox menu, one
 * row per board (the shared `Menu`, docs/design/overlays.md). Rows are one
 * line, the slug truncated with the board's name and slug as the tooltip;
 * "All boards" (shown while some are chosen) clears the choice. The menu
 * stays open while toggling; typing filters the boards; Esc or a pick
 * returns focus to the trigger, and so does a live update that removes the
 * row with focus. Board names and slugs are agent-written: text only.
 */
function BoardFilter(props: {
  boards: () => readonly Entry[];
  chosen: () => readonly string[];
  summary: () => string;
  toggle: (id: string, on: boolean) => void;
  clear: () => void;
}): JSX.Element {
  const ALL = "all";
  const items = (): MenuItem[] => [
    ...props.boards().map((entry): MenuItem => {
      const slug = entry.ctx.slug();
      return {
        id: entry.id,
        label: slug,
        keywords: entry.name,
        kind: "checkbox",
        checked: props.chosen().includes(entry.id),
        title: redactText(entry.name === slug ? slug : `${entry.name} (${slug})`),
        data: { board: entry.slug },
        group: "boards",
      };
    }),
    // Board ids are `brd_…`, so `all` names no board.
    ...(props.chosen().length > 0 ? [{ id: ALL, label: "All boards", group: "reset", testid: "board-filter-all" }] : []),
  ];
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
            props.clear();
            return "keep";
          }
          props.toggle(item.id, item.checked !== true);
          return "keep";
        }}
      >
        <span>Boards</span> <strong>{props.summary()}</strong>
      </MenuButton>
    </div>
  );
}
