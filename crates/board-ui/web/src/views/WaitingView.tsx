// The "Waiting on you" view (`#/waiting`): a triage list of every item whose
// question waits on the signed-in agent, on the left, and the selected item's
// panel (`ItemPanel`, `layout: "pane"`) in the main panel, as Linear's Inbox
// and Triage. A lazy chunk (`lazyPanel` in `App.tsx`); the header entry, the
// route and the feed stay in the entry.
//
// - Events, resets and list reads update the list only. No stream event, reset
//   or read result unmounts or replaces the open pane, which is keyed by the
//   item id alone.
// - The pane changes only on the viewer's action (row click, keyboard move,
//   Escape, a link or route change, all through the leave check when the pane
//   holds unsaved work or uploads in flight) and after the viewer's own
//   answer, reply, comment or Clear in this pane once its requests and uploads
//   settle (opening the next visible row, else `#/waiting`).
// - When the open item is no longer listed (another client ended the wait, or
//   the item was deleted), the pane stays mounted with its note.
// - Rows come from the view's own pages (`WaitingPages`, up to 500 waits,
//   newest wait first; the session feed's page shows until the first read),
//   plus the addressed item while its own read shows it waits on the viewer.
//   The address read only adds a row, never removes a listed one.
// - Each board with an item opened here gets a BoardController (membership,
//   labels, the panel's events), and one event stream carries them all.
import { createEffect, createMemo, createResource, createSignal, For, getOwner, on, onCleanup, Show, untrack, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import type { ConnectionState } from "../api/sse";
import { BOARD_ROLES_FEATURE, type ItemCard, type ItemKind, type Rpc } from "../api/types";
import { setHash } from "../egress";
import { onDraftsChanged, relocate, unsavedPlaces } from "../navGuard";
import { parseUnifiedRoute } from "../route";
import { redactText } from "../safeLinks";
import type { Identity } from "../session";
import { listAgents } from "../store/agents";
import { BoardController } from "../store/controller";
import { askedBy, countText, WAITING_PAGE } from "../store/waiting";
import { boardsToDrop, nextAfter, PAGE_CAP, rowsOf, WaitingPages, type TriageRow } from "../store/triage";
import { Button } from "../ui/Button";
import { bridge } from "./bridge";
import { Entries } from "./entries";
import { minuteNow } from "./clock";
import { ago, type InboxUi } from "./Inbox";
import { createMultiBoardPanelState, MultiBoardItemPanel, MultiBoardStream, type BoardEntry } from "./multiBoard";
import type { PresenceUi } from "./Presence";
import { createToast, Topbar } from "./Topbar";
import type { WaitingUi } from "./Waiting";
import "../styles/waiting-view.css";

/** One column below this width (docs/design/layout.md). */
const NARROW = "(max-width: 767px)";
const narrow = (): boolean => matchMedia(NARROW).matches;
/** An item selected in the view: `#/waiting/b/<board>/i/<number>`. */
const waitingItemHash = (board: string, item: number): string => `#/waiting/b/${encodeURIComponent(board)}/i/${item}`;
/**
 * A row's address names its board by id, never by slug: a slug can pass to
 * another board before a pick or a Back reaches the address. Only a link
 * that came in by slug keeps it (its address read resolves it then).
 */
const rowAddress = (card: ItemCard): { key: string; hash: string } => ({ key: `${card.board_id}#${card.number}`, hash: waitingItemHash(card.board_id, card.number) });
const questionCount = (n: number): string => (n === 1 ? "1 question" : `${n} questions`);

interface OpenPane {
  id: string;
  boardId: string;
  number: number;
  kind: ItemKind;
  visit: number;
}

interface PaneSeed {
  id: string;
  board_id: string;
  number: number;
  kind: ItemKind;
}

export interface WaitingViewProps {
  client: ApiClient;
  identity: Identity;
  /** The selected item (from the address), if any. */
  item: () => { slug: string; number: number } | null;
  inbox: InboxUi | null;
  presence: PresenceUi | null;
  waiting: WaitingUi;
  onUnauthorized: () => void;
}

export default function WaitingView(props: WaitingViewProps): JSX.Element {
  const manifest = props.client.manifest;
  const feed = props.waiting.feed;
  const owner = getOwner();
  const [conn, setConn] = createSignal<ConnectionState>("connecting");
  const { notify, view: toast, dispose: disposeToast } = createToast("status", false);

  // ---- Rows ----
  /** The feed, tracked: read it through this to follow every change. */
  const live = (): typeof feed => {
    props.waiting.tick();
    return feed;
  };
  const slugOf = (card: ItemCard): string => {
    props.waiting.tick();
    return feed.slug(card.board_id) ?? card.board_id;
  };
  // The view's pages once read; the feed's page until then (disabled during resets).
  const [pagesTick, setPagesTick] = createSignal(0, { equals: false });
  /** The paged read: loading until one works (the feed's page shows meanwhile), failed when the last one failed. */
  const [pagesState, setPagesState] = createSignal<"loading" | "ok" | "failed">("loading");
  /** After a stream reset the feed's page has no reset guard: stop reading live `feed.items`. */
  let feedFallback = true;
  const pages = new WaitingPages(feed.rpc, feed.self, (ok) => {
    setPagesState(ok ? "ok" : "failed");
    for (const item of pages.items ?? []) feed.readSlug(item.board_id);
    // A new list read supersedes a pending address read, and the address read starts again after it.
    if (ok && extraBusy) {
      dropRead();
      readFor = null;
    }
    setPagesTick(0);
  });
  if (props.inbox !== null) {
    onCleanup(
      props.inbox.onReset(() => {
        // Drop the unguarded feed fallback on an inbox reset so pre-reset feed reads never publish.
        feedFallback = false;
        pages.onInboxReset();
        setPagesTick(0);
      }),
    );
  }
  /**
   * Address visits: every change of the route address (a pick, a link, Back,
   * Forward) is a new one, and nothing known about the item in one visit is
   * used in another (a board's slug can be reused). Resets never bump it.
   */
  const [visit, setVisit] = createSignal(0);
  /**
   * The address read of this visit: `get_item`, through the daemon's access
   * check. `card` is null when it is not readable or does not wait on the
   * viewer: then it adds no row (and never removes a listed one). `read` is
   * the item as read (null when the read failed): the source of the board link.
   */
  type AddressRead = { visit: number; id: string | null; card: ItemCard | null; read: ItemCard | null };
  const [extra, setExtra] = createSignal<AddressRead | null>(null);
  const [failedVisit, setFailedVisit] = createSignal<number | null>(null);
  const [addressBusy, setAddressBusy] = createSignal(false);
  const addressFailed = (): boolean => failedVisit() === visit();
  /** The id of the row the viewer picked for this visit. */
  const [pickedId, setPickedId] = createSignal<string | null>(null);
  /** The open pane, keyed by item id alone: never cleared by stream events, resets or list reads. */
  const [pane, setPane] = createSignal<OpenPane | null>(null);
  const paneId = createMemo((): string | null => pane()?.id ?? null);
  /** A pick made just before its address change: the next visit takes it if the address matches. */
  let pick: { key: string; card: PaneSeed } | null = null;
  let asking: string | null = null;
  /** The newest address read: an answer from an older one is dropped. One read at a time; a call meanwhile is one read after it. */
  let generation = 0;
  let extraBusy = false;
  let again = false;
  /** The open item whose deletion was observed (keeps the pane mounted with its deleted note). */
  const [deletedId, setDeletedId] = createSignal<string | null>(null);
  /** Drops the pending address read: its answer, when it comes, changes nothing. */
  function dropRead(): void {
    generation++;
    extraBusy = false;
    again = false;
    asking = null;
    setAddressBusy(false);
  }
  /** The address read of this visit, if any. */
  const addressRead = (): AddressRead | null => {
    const known = extra();
    return known !== null && known.visit === visit() ? known : null;
  };
  /** The list shows once a read of it worked: the view's pages, or the session feed's page until a reset. */
  const ready = (): boolean => {
    pagesTick();
    return pages.items !== null || (feedFallback && live().loaded);
  };
  const readExtra = (key: string, mine: number): void => {
    if (asking === key && extraBusy) {
      again = true;
      return;
    }
    asking = key;
    extraBusy = true;
    again = false;
    setAddressBusy(true);
    const read = ++generation;
    void props.client
      .rpc("get_item", { item: key })
      .then(
        ({ item }) => {
          if (read !== generation) return;
          if (pages.isDeleted(item.id)) {
            setExtra({ visit: mine, id: item.id, card: null, read: null });
            setFailedVisit(null);
            return;
          }
          feed.readSlug(item.board_id);
          setExtra({ visit: mine, id: item.id, card: item.waiting_on?.id === feed.self ? item : null, read: item });
          setFailedVisit(null);
        },
        (error: unknown) => {
          if (read !== generation) return;
          if (isApiError(error) && (error.code === "not_found" || error.code === "forbidden")) {
            setExtra({ visit: mine, id: addressId(), card: null, read: null });
            setFailedVisit(null);
          } else {
            setFailedVisit(mine);
          }
        },
      )
      .finally(() => {
        if (read !== generation) return;
        extraBusy = false;
        if (again) readExtra(key, mine);
        else setAddressBusy(false);
      });
  };
  /** The pages' items (the feed's page until the view's first read or a reset) and whether more pages wait past them. */
  const listed = (): { items: ItemCard[]; more: boolean } => {
    pagesTick();
    // Until a paged read works, the feed's one page (unless disabled by a reset), with its own `more`.
    if (pages.items !== null) return { items: pages.items, more: pages.more };
    if (feedFallback) {
      props.waiting.tick();
      return { items: feed.items.filter((card) => !pages.isDeleted(card.id)), more: feed.more };
    }
    return { items: [], more: false };
  };
  // Each new read of the feed (a notice, a board event) starts a new list read.
  let seen = feed.items;
  createEffect(() => {
    props.waiting.tick();
    if (feed.items === seen) return;
    seen = feed.items;
    pages.refresh();
  });
  // The address read only adds a row, never removes a listed one: a listed row leaves on the next successful list read (or deletion).
  const rows = createMemo((): TriageRow[] => {
    const read = addressRead();
    const extraCard = read?.card ?? null;
    const add = extraCard !== null && !pages.isDeleted(extraCard.id) ? extraCard : null;
    return rowsOf(listed().items, add);
  });
  const capped = (): boolean => listed().more && pages.items !== null;
  const visible = rows;
  // Rows keyed by item id: a read of the list (new card objects) updates each row in place, so its
  // node, hover and focus stay.
  const rowById = createMemo(() => new Map(visible().map((row) => [row.card.id, row])));
  const sameIds = (a: string[], b: string[]): boolean => a.length === b.length && a.every((id, i) => id === b[i]);
  const rowIds = createMemo(() => visible().map((row) => row.card.id), [], { equals: sameIds });
  /** Every row's id (the filter aside): a row that leaves this list ended its wait. */
  const listIds = createMemo(() => rows().map((row) => row.card.id), [], { equals: sameIds });
  const refresh = (): void => {
    pages.refresh();
    void feed.load();
  };
  // Opening the view reads again, as the quick view does, and reads its own pages.
  feed.panelOpened();
  pages.refresh();
  onCleanup(() => pages.dispose());

  // ---- Selection and pane ----
  const addressKey = createMemo((): string | null => {
    const item = props.item();
    return item === null ? null : `${item.slug}#${item.number}`;
  });
  /** The open pane's item id once the viewer's own answer, reply, comment or Clear settled. */
  const [answeredPane, setAnsweredPane] = createSignal<string | null>(null);
  // Each route address change is a new visit: its own address read, and only its own pick.
  let readFor: string | null = null;
  createEffect(
    on(addressKey, (key) => {
      if (extraBusy) dropRead();
      readFor = null;
      setAnsweredPane(null);
      setFailedVisit(null);
      const picked = key !== null && pick !== null && pick.key === key ? pick.card : null;
      pick = null;
      setPickedId(picked?.id ?? null);
      const nextVisit = untrack(visit) + 1;
      setVisit(nextVisit);
      if (key === null) {
        setPane(null);
      } else if (picked !== null) {
        setPane((current) => (current !== null && current.id === picked.id ? { ...current, visit: nextVisit } : { id: picked.id, boardId: picked.board_id, number: picked.number, kind: picked.kind, visit: nextVisit }));
      } else {
        setPane(null);
      }
    }),
  );
  // A direct link (or Back/Forward) opens its pane once the address read confirms the item waits on the viewer.
  // Never replaces or unmounts an already open pane.
  createEffect(() => {
    const read = addressRead();
    if (read === null || read.card === null) return;
    const card = read.card;
    setPane((current) => {
      if (current !== null && (current.id === card.id || current.visit === read.visit)) return current;
      return { id: card.id, boardId: card.board_id, number: card.number, kind: card.kind, visit: read.visit };
    });
  });
  /** The address's item id this visit: the address read's, else the viewer's pick, else the mounted pane's. */
  const addressId = (): string | null => addressRead()?.id ?? pickedId() ?? paneId();
  /** The selected row in the current list, by id. */
  const selected = createMemo((): TriageRow | null => {
    const id = addressId();
    return id === null ? null : (rows().find((row) => row.card.id === id) ?? null);
  });
  /** The list order when the open pane's item was last listed, so advancing after answering picks the right neighbor. */
  const paneOrder = createMemo<{ id: string; order: string[] } | null>((last) => {
    const id = paneId();
    if (id === null) return null;
    const ids = listIds();
    if (ids.includes(id)) return { id, order: ids };
    return last?.id === id ? last : { id, order: [id] };
  }, null);
  const [draftsTick, setDraftsTick] = createSignal(0, { equals: false });
  onCleanup(onDraftsChanged(() => setDraftsTick(0)));
  /** The open pane's upload count (its item panel hands it over; draft watchers hear when it is back to 0). */
  let paneUploads = (): number => 0;
  /** Any unsaved draft (every leave-scoped guard place) or upload running in the pane. */
  const paneBusy = (): boolean => {
    draftsTick();
    return unsavedPlaces().length > 0 || paneUploads() > 0;
  };
  // The address read runs on the route alone (never waits for the list to load), and again after a list read that lacks the item.
  createEffect(() => {
    const key = addressKey();
    const mine = visit();
    if (key === null) return;
    const id = addressId();
    // Always tracked: a list read that drops a pending address read must run this again.
    const items = listed().items;
    const listedNow = id !== null && items.some((card) => card.id === id);
    const stamp = listedNow ? `${mine}` : `${mine} ${pages.gen}`;
    if (stamp === readFor) return;
    readFor = stamp;
    untrack(() => readExtra(key, mine));
  });
  /** One note above the pane: transient address failure, open-item deletion, non-waiting item, or initial address load. */
  const paneNote = (): { testid: string; text: string; role?: "alert" | "status"; muted?: boolean; retry?: boolean } | null => {
    if (addressFailed()) return { testid: "waiting-address-error", text: "Could not load this item.", role: "alert", retry: true };
    if (paneId() !== null && paneId() === deletedId()) return { testid: "waiting-deleted", text: "This item was deleted.", muted: true };
    if (addressRead()?.card === null && selected() === null) {
      return { testid: "waiting-not-listed", text: "This item is not waiting on you.", muted: true };
    }
    if (paneId() === null && addressBusy()) return { testid: "waiting-address-loading", text: "Loading…", role: "status", muted: true };
    return null;
  };
  /** By id: the rows are new objects on every read, the selection is not. */
  const selectedId = createMemo(() => selected()?.card.id ?? null);
  const activeDescendant = (): string | undefined => {
    const id = selectedId();
    return id !== null && rowById().has(id) ? `waiting-row-${id}` : undefined;
  };
  let gutter: HTMLUListElement | undefined;
  /** Focus the panel once it mounts (Enter, or a move made from the panel). */
  let focusPane = false;
  /** The next selection keeps the list's scroll as it is (the move after the answered row leaves). */
  let keepScroll = false;
  const paneHasFocus = (): boolean => document.getElementById("item-panel")?.contains(document.activeElement) ?? false;
  const toPaneFocus = (): void => {
    focusPane = true;
    document.getElementById("item-panel")?.focus();
  };
  const focusList = (preventScroll = false): void => {
    if (visible().length > 0 && gutter !== undefined && gutter.isConnected) gutter.focus({ preventScroll });
  };
  const select = (row: TriageRow, toPane = paneHasFocus()): void => {
    if (row.card.id === paneId()) {
      if (toPane) toPaneFocus();
      return;
    }
    const { key, hash } = rowAddress(row.card);
    pick = { key, card: row.card };
    // Narrow, the item takes the page: the focus goes with it. Opening it from the list adds a history
    // entry (Back returns to the list); a move from item to item replaces the entry.
    focusPane = toPane || narrow();
    if (narrow() && props.item() === null) {
      setHash(hash);
    } else relocate(hash);
  };
  const markAnswered = (id: string): void => {
    if (paneId() !== id) return;
    setAnsweredPane(id);
    void feed.load();
    pages.refresh();
    const key = addressKey();
    if (key !== null && addressRead()?.card?.id === id) readExtra(key, visit());
  };
  // Advance ONLY after the viewer's own answer, reply, comment or Clear in this pane, once its requests
  // and uploads have settled and the answered row has left the list. Never advances on an external change.
  createEffect(() => {
    const id = answeredPane();
    const order = paneOrder();
    if (id === null || paneId() !== id || order === null || order.id !== id) return;
    if (paneBusy() || listIds().includes(id) || parseUnifiedRoute(location.hash, "waiting")?.item === undefined) return;
    setAnsweredPane(null);
    const ids = rowIds();
    const visibleRows = rowById();
    const before = order.order.filter((candidate) => candidate === id || visibleRows.has(candidate));
    const next = nextAfter(before, id, ids);
    const row = next === null ? undefined : visibleRows.get(next);
    if (row === undefined) relocate("#/waiting");
    else {
      keepScroll = true;
      select(row, paneHasFocus() || document.activeElement === null || document.activeElement === document.body);
    }
  });
  const backToList = (): void => {
    if (narrow() && props.item() !== null) {
      setHash("#/waiting");
      return;
    }
    focusList();
  };
  // Wide, with nothing selected: the first row, as Linear's Inbox, once every page is read (the feed's one
  // page is in board order). A link or a row the viewer picked meanwhile wins.
  createEffect(() => {
    const first = visible()[0];
    if (pages.items !== null && props.item() === null && first !== undefined && !narrow()) {
      const { key, hash } = rowAddress(first.card);
      pick = { key, card: first.card };
      relocate(hash);
    }
  });
  // Back to the list (narrow, or after answering the last wait): focus the list.
  createEffect(
    on(
      () => props.item() === null,
      (none) => {
        if (!none) return;
        queueMicrotask(() => {
          focusList(true);
        });
      },
      { defer: true },
    ),
  );
  const step = (by: number): void => {
    const list = visible();
    const at = list.findIndex((row) => row.card.id === selectedId());
    const to = list[at < 0 ? 0 : Math.min(list.length - 1, Math.max(0, at + by))];
    if (to !== undefined && to.card.id !== selectedId()) select(to, false);
  };
  const onListKey = (e: KeyboardEvent): void => {
    // A control inside the list keeps its own keys (Enter on a button).
    if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing || (e.target instanceof Element && e.target !== e.currentTarget && e.target.closest("button, a, input") !== null)) return;
    const list = visible();
    const pickRow = (to: TriageRow | undefined): void => {
      if (to !== undefined && to.card.id !== selectedId()) select(to, false);
    };
    const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    const go: Record<string, () => void> = {
      ArrowDown: () => step(1),
      j: () => step(1),
      ArrowUp: () => step(-1),
      k: () => step(-1),
      Home: () => pickRow(list[0]),
      End: () => pickRow(list.at(-1)),
      Enter: toPaneFocus,
      o: toPaneFocus,
    };
    const run = go[key];
    if (run === undefined || e.shiftKey) return;
    e.preventDefault();
    if (!e.repeat) run();
  };
  const rowEl = (id: string): HTMLElement | null => document.getElementById(`waiting-row-${id}`);
  createEffect(
    on(selectedId, (id) => {
      if (id !== null && !keepScroll) rowEl(id)?.scrollIntoView({ block: "nearest" });
      keepScroll = false;
    }),
  );

  // ---- Boards and their stream ----
  const roles = manifest?.features.includes(BOARD_ROLES_FEATURE) ?? false;
  /** Each board's entry in its own root: dropping it releases its controller, bridge and listeners. */
  const entries = new Entries<BoardEntry>(owner);
  const [boardsTick, setBoardsTick] = createSignal(0, { equals: false });
  /** Reads the list again (one read at a time; a call meanwhile is one read after it); the address item's read follows it. */
  const rereadAll = (): void => pages.refresh();
  const stream = new MultiBoardStream<BoardEntry>({
    client: props.client,
    entries,
    presence: props.presence,
    hasInbox: props.inbox !== null,
    onState: setConn,
    onUnauthorized: props.onUnauthorized,
    onEvent: (envelope) => {
      props.waiting.applyBoardEvent(envelope);
      // Read the list again only for events that change it: a deletion (tombstoned immediately),
      // a move to another board, or a wait or title change on a listed row.
      const data = (envelope.data ?? {}) as { item_id?: unknown; fields?: unknown };
      const touched = envelope.item ?? data.item_id;
      if (envelope.kind === "item_deleted" && typeof touched === "string") {
        const wasListed = untrack(listIds).includes(touched);
        pages.noteDeleted(touched);
        if (untrack(addressRead)?.card?.id === touched) setExtra((prev) => (prev === null ? null : { ...prev, card: null, read: null }));
        if (untrack(paneId) === touched) setDeletedId(touched);
        setPagesTick(0);
        if (pages.busy || wasListed) pages.refresh();
        return;
      }
      const fields = Array.isArray(data.fields) ? data.fields : [];
      const changesList = envelope.kind === "item_board_changed" || (envelope.kind === "item_updated" && (fields.includes("waiting_on") || fields.includes("title")));
      if (changesList && typeof touched === "string" && untrack(listIds).includes(touched)) pages.refresh();
    },
    onReset: () => {
      // A board-stream reset touches the list only; the mounted pane stays untouched.
      pages.clear();
      feedFallback = false;
      dropRead();
      setExtra(null);
      setFailedVisit(null);
      readFor = null;
      setPagesState("loading");
      setPagesTick(0);
      void feed.load();
      rereadAll();
    },
  });
  const connection = (): ConnectionState => {
    boardsTick();
    return entries.size === 0 ? "live" : conn();
  };
  /** The board's entry, made (and loaded) the first time one of its items opens here. */
  const entryFor = (id: string): BoardEntry =>
    entries.open(id, () => {
      const controller = new BoardController(props.client.rpc, id, { kind: "task", self: props.client.agent?.id ?? null, roles });
      const entry: BoardEntry = { id, controller, view: bridge(controller.store) };
      onCleanup(stream.attach(entry, { onSubsequent: rereadAll, onAny: () => setBoardsTick(0) }));
      onCleanup(() => controller.dispose());
      void controller.load().catch((error: unknown) => {
        if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
      });
      return entry;
    });
  // Boards that no row and not the mounted pane use: their controller and their place in the stream go (bounded by the rows).
  createEffect(() => {
    const drop = boardsToDrop(entries.keys(), rows(), pane()?.boardId ?? null);
    if (drop.length === 0) return;
    untrack(() => {
      for (const id of drop) {
        const entry = entries.get(id);
        if (entry === undefined) continue;
        stream.drop(entry);
        entries.drop(id);
      }
      setBoardsTick(0);
      stream.queueRestart();
    });
  });
  onCleanup(() => {
    stream.dispose();
    entries.dropAll();
    disposeToast();
  });

  // ---- The panel ----
  const [agents] = createResource(() => listAgents(props.client.rpc).catch(() => []));
  const panelState = createMultiBoardPanelState(props.client);
  /** The pane's three writes that can end the wait outlive their panel (another row selected meanwhile). */
  const paneRpc = ((method, params, signal, meta) => {
    const ends = method === "answer_wait" || method === "add_comment" || method === "clear_waiting";
    const result = props.client.rpc(method, params, ends ? undefined : signal, meta);
    // The viewer's own write that can end the wait on them: move on once it settles (never on an external change).
    const id = untrack(paneId);
    if (ends && id !== null && untrack(listIds).includes(id)) void result.then(() => markAnswered(id), () => undefined);
    return result;
  }) as Rpc;

  return (
    <div class="app waiting-app">
      <Topbar client={props.client} identity={props.identity} title="Waiting on you" waiting={props.waiting} inbox={props.inbox} connection={connection()} />
      <div class="waiting-view" data-testid="waiting-view" data-open={props.item() !== null ? "true" : undefined}>
        <section class="waiting-gutter" aria-label="Waiting on you">
          <div class="waiting-gutter-head">
            <h2>Waiting on you</h2>
            <span class="muted" data-testid="waiting-view-count">
              {countText({ items: rows(), more: listed().more })}
            </span>
            <span class="spacer" />
            <Button size="sm" testid="waiting-refresh" onClick={refresh}>
              Refresh
            </Button>
          </div>
          {/* Until every page is read, the list says so; a failed read offers Retry and keeps the rows shown. */}
          <Show when={pagesState() !== "ok"}>
            <p
              class={pagesState() === "failed" ? "waiting-gutter-note" : "muted waiting-gutter-note"}
              role={pagesState() === "failed" ? "alert" : "status"}
              data-testid="waiting-pages-state"
              data-state={pagesState()}
            >
              {pagesState() === "failed" ? "Could not load all waits." : "Loading all waits…"}
              <Show when={pagesState() === "failed"}>
                {" "}
                <Button
                  size="sm"
                  testid="waiting-retry"
                  onClick={() => {
                    setPagesState("loading");
                    pages.refresh();
                  }}
                >
                  Retry
                </Button>
              </Show>
            </p>
          </Show>
          <Show
            when={ready()}
            fallback={<p class="muted waiting-gutter-note">{live().error ? "Could not load what waits on you." : "Loading…"}</p>}
          >
            <Show when={visible().length > 0} fallback={<p class="muted waiting-gutter-note" data-testid="waiting-view-empty">Nothing is waiting on you.</p>}>
              <ul
                ref={gutter}
                class="waiting-rows"
                role="listbox"
                aria-label="Items waiting on you"
                tabindex="0"
                aria-activedescendant={activeDescendant()}
                data-testid="waiting-rows"
                onKeyDown={onListKey}
              >
                <For each={rowIds()}>
                  {(id) => {
                    // The row's latest data, by id (kept for the moment its id leaves the list).
                    let last = rowById().get(id) as TriageRow;
                    const row = (): TriageRow => (last = rowById().get(id) ?? last);
                    const questions = (): number => row().card.waiting_questions?.length ?? 0;
                    return (
                      <li
                        id={`waiting-row-${row().card.id}`}
                        role="option"
                        class="waiting-row"
                        aria-selected={selectedId() === row().card.id}
                        data-testid="waiting-row"
                        data-ref={`${slugOf(row().card)}#${row().card.number}`}
                        onClick={() => select(row(), false)}
                      >
                        {/* Line 1: the title takes the width; the board's slug gives way first, "#n" never. */}
                        <span class="waiting-row-line">
                          <span class="waiting-row-title">{redactText(row().card.title)}</span>
                          <span class="find-ref waiting-row-ref">
                            <span class="waiting-row-slug">{slugOf(row().card)}</span>
                            <span class="waiting-row-number">#{row().card.number}</span>
                          </span>
                        </span>
                        <span class="waiting-row-line">
                          <span class="waiting-row-meta">
                            <span class="waiting-row-asker">{askedBy(row().card) === null ? "asked" : redactText(`@${askedBy(row().card)}`)}</span>
                            <Show when={questions() > 0}>
                              <span class="waiting-row-mark">{questionCount(questions())}</span>
                            </Show>
                          </span>
                          <span class="waiting-row-age muted">
                            <Show when={row().card.waiting_since}>{(since) => ago(since(), minuteNow())}</Show>
                          </span>
                        </span>
                      </li>
                    );
                  }}
                </For>
              </ul>
            </Show>
            <Show when={capped()}>
              <p class="muted waiting-gutter-note">Showing the first {PAGE_CAP * WAITING_PAGE}.</p>
            </Show>
          </Show>
        </section>
        <div class="waiting-pane" data-testid="waiting-pane">
          <Show when={paneNote()}>
            {(note) => (
              <p class={note().muted ? "muted waiting-pane-note" : "waiting-pane-note"} role={note().role} data-testid={note().testid}>
                {note().text}
                <Show when={note().retry}>
                  {" "}
                  <Button
                    size="sm"
                    testid="waiting-address-retry"
                    onClick={() => {
                      const key = addressKey();
                      if (key !== null) readExtra(key, visit());
                      if (pagesState() === "failed") {
                        setPagesState("loading");
                        pages.refresh();
                      }
                    }}
                  >
                    Retry
                  </Button>
                </Show>
              </p>
            )}
          </Show>
          {/* Keyed by item id alone: stream resets, list reads, external wait changes and moves keep the pane mounted. */}
          <Show when={paneId()} keyed>
            {(id: string) => {
              const opened = untrack(pane);
              if (opened === null) return null;
              const entry = entryFor(opened.boardId);
              const order = (): string[] => visible().map((r) => r.card.id);
              return (
                <MultiBoardItemPanel
                  client={props.client}
                  identity={props.identity}
                  entry={entry}
                  stream={stream}
                  state={panelState}
                  number={opened.number}
                  mount={0}
                  kind={opened.kind}
                  addressBoard={opened.boardId}
                  slug={() => {
                    props.waiting.tick();
                    return feed.slug(opened.boardId) ?? opened.boardId;
                  }}
                  boardSlug={(bid) => feed.slug(bid)}
                  rpc={paneRpc}
                  agents={agents}
                  presence={props.presence}
                  notify={notify}
                  onLabelsTick={() => boardsTick()}
                  relocate={(to, number) => {
                    // Moved to another board: read the list again; update the address only when the pane has no unsaved work.
                    void feed.load();
                    pages.refresh();
                    if (paneBusy()) return;
                    const moved = rows().find((r) => r.card.id === id)?.card;
                    pick = { key: `${to}#${number}`, card: moved ? { ...moved, board_id: to, number } : { id, board_id: to, number, kind: opened.kind } };
                    relocate(waitingItemHash(to, number));
                  }}
                  close={backToList}
                  layout="pane"
                  uploads={(count) => (paneUploads = count)}
                  walk={{
                    key: () => selected()?.card.id ?? null,
                    order,
                    card: (targetId) => {
                      const r = rowById().get(targetId);
                      return r === undefined ? undefined : { key: targetId, go: () => select(r, true) };
                    },
                    open: (item) => item.go(),
                  }}
                  shown={(up) => {
                    if (!up || !focusPane) return;
                    focusPane = false;
                    document.getElementById("item-panel")?.focus();
                  }}
                  deleted={() => setDeletedId(id)}
                  remount={() => undefined}
                  onUnauthorized={props.onUnauthorized}
                />
              );
            }}
          </Show>
        </div>
      </div>
      {toast()}
    </div>
  );
}
