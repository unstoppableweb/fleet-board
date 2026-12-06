// The "Waiting on you" view (`#/waiting`): a triage list of
// every item whose question waits on the signed-in agent, on the left, and
// the selected item's panel (`ItemPanel`, `layout: "pane"`) in the main
// panel, as Linear's Inbox and Triage. A lazy chunk (`lazyPanel` in
// `App.tsx`); the header entry, the route and the feed stay in the entry.
//
// - Rows come from the view's own pages (`WaitingPages`: every page up to a
//   cap, read when the view opens; the session feed's one page shows until
//   then), plus the address item while its own read
//   shows it waits on the viewer (`store/triage.ts`). A wait that ends (an
//   answer, a reply, Clear, from anywhere) leaves the list on the next read,
//   and when it was the selected row, the next row takes the selection.
// - The selected item is in the address (`#/waiting/b/<board id>/i/<n>`). A new
//   selection replaces the entry (`relocate`: unsaved drafts ask first);
//   below 768 px it adds one, so Back returns to the list, at its scroll.
// - Each board with an item opened here gets a BoardController (membership,
//   labels, the panel's events) for the view's life, and one event stream
//   carries them all, as in the unified view.
// - Keys: J/K and the arrows, Home/End and Enter/O in the list (local to the
//   listbox); in the panel, the page's J/K walk the list (`walk`) and Esc
//   returns to the list without closing the panel.
import { createEffect, createMemo, createResource, createSignal, For, getOwner, on, onCleanup, Show, untrack, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { EventStream, type ConnectionState } from "../api/sse";
import { cursorSeq, CROSS_BOARD_DEPENDENCIES_FEATURE, ITEM_DUE_FEATURE, ITEM_FIELDS_FEATURE, MENTIONS_FEATURE, OWNER_GUARD_FEATURE, RELATIONS_FEATURE, BOARD_ROLES_FEATURE, type EventEnvelope, type ItemCard, type Rpc } from "../api/types";
import { setHash } from "../egress";
import { hasAttachments, hasDependencies, hasSubscriptionLevels } from "../features";
import { onDraftsChanged, relocate, unsavedPlaces } from "../navGuard";
import { itemHash, parseUnifiedRoute } from "../route";
import { redactText } from "../safeLinks";
import { waitingEntry, type Identity } from "../session";
import { listAgents } from "../store/agents";
import { BoardController } from "../store/controller";
import { askedBy, countText, WAITING_PAGE } from "../store/waiting";
import { boardsToDrop, nextAfter, PAGE_CAP, rowsOf, WaitingPages, type TriageRow } from "../store/triage";
import { Button } from "../ui/Button";
import { SearchField } from "../ui/SearchField";
import { Connection } from "./BoardView";
import { bridge, type View } from "./bridge";
import { Entries } from "./entries";
import { minuteNow } from "./clock";
import { ago, InboxButton, type InboxUi } from "./Inbox";
import { lazyPanel } from "./lazy";
import type { PresenceUi } from "./Presence";
import { hasPullRequests } from "./PullRequests";
import { SignedIn } from "./SignedIn";
import { Brand } from "./Topbar";
import { WaitingEntry, type WaitingUi } from "./Waiting";
import "../styles/waiting-view.css";

const ItemPanel = lazyPanel(() => import("./ItemPanel").then((m) => m.ItemPanel), "the item");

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

/** A board with an item opened here. */
interface Entry {
  id: string;
  controller: BoardController;
  view: View;
}

export default function WaitingView(props: WaitingViewProps): JSX.Element {
  const manifest = props.client.manifest;
  const feed = props.waiting.feed;
  const owner = getOwner();
  const [conn, setConn] = createSignal<ConnectionState>("connecting");
  const [toast, setToast] = createSignal<string | null>(null);
  let toastTimer: ReturnType<typeof setTimeout> | undefined;
  const notify = (text: string): void => {
    setToast(text);
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => setToast(null), 5000);
  };

  // ---- Rows ----
  const [filter, setFilter] = createSignal("");
  /** The feed, tracked: read it through this to follow every change. */
  const live = (): typeof feed => {
    props.waiting.tick();
    return feed;
  };
  const slugOf = (card: ItemCard): string => {
    props.waiting.tick();
    return feed.slug(card.board_id) ?? card.board_id;
  };
  // The view's pages once read; the feed's page until then.
  const [pagesTick, setPagesTick] = createSignal(0, { equals: false });
  /** The paged read: loading until one works (the feed's page shows meanwhile), failed when the last one failed. */
  const [pagesState, setPagesState] = createSignal<"loading" | "ok" | "failed">("loading");
  /** After a stream reset the feed's page belongs to the old timeline: the list waits for a new read. */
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
  if (props.inbox !== null) onCleanup(props.inbox.onReset(pages.onInboxReset));
  /**
   * Address visits: every change of the address (a pick, a link, Back,
   * Forward) is a new one, and nothing known about the item in one visit is
   * used in another (a board's slug can be reused).
   */
  const [visit, setVisit] = createSignal(0);
  /**
   * The address read (A) of this visit: `get_item`, through the daemon's
   * access check. `card` is null when it is not readable or does not wait on
   * the viewer: then it adds no row. `read` is the item as read (null when the
   * read failed): the only source of the pane's link.
   */
  type AddressRead = { visit: number; id: string | null; card: ItemCard | null; read: ItemCard | null };
  const [extra, setExtra] = createSignal<AddressRead | null>(null);
  const [failedVisit, setFailedVisit] = createSignal<number | null>(null);
  const addressFailed = (): boolean => failedVisit() === visit();
  /** The id of the row the viewer picked for this visit (the address read decides when it says otherwise). */
  const [pickedId, setPickedId] = createSignal<string | null>(null);
  /** A pick made just before its address change: the next visit takes it if the address is the picked one. */
  let pick: { key: string; id: string } | null = null;
  let asking: string | null = null;
  /** The newest read: an answer from an older one is dropped. One read at a time; a call meanwhile is one read after it. */
  let generation = 0;
  let extraBusy = false;
  let again = false;
  /** Drops the pending address read: its answer, when it comes, changes nothing. */
  function dropRead(): void {
    generation++;
    extraBusy = false;
    again = false;
    asking = null;
  }
  /** The address read of this visit, if any. */
  const addressRead = (): AddressRead | null => {
    const known = extra();
    return known !== null && known.visit === visit() ? known : null;
  };
  /** The list shows once a read of it worked: the view's pages or the session feed's page (either can fail alone). */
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
    const read = ++generation;
    void props.client
      .rpc("get_item", { item: key })
      .then(
        ({ item }) => {
          if (read !== generation) return;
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
            const last = selection()?.row.card;
            if (addressRead() === null && last !== undefined) setExtra({ visit: mine, id: last.id, card: last, read: null });
          }
        },
      )
      .finally(() => {
        if (read !== generation) return;
        extraBusy = false;
        if (again) readExtra(key, mine);
      });
  };
  /** The pages' items (the feed's page until the view's first read) and whether more pages wait past them. */
  const listed = (): { items: ItemCard[]; more: boolean } => {
    props.waiting.tick();
    pagesTick();
    // Until a paged read works, the feed's one page, with its own `more`: never shown as the whole list.
    if (pages.items !== null) return { items: pages.items, more: pages.more };
    return feedFallback ? { items: feed.items, more: feed.more } : { items: [], more: false };
  };
  // Each new read of the feed (a notice, a board event) starts a new list read.
  let seen = feed.items;
  createEffect(() => {
    props.waiting.tick();
    if (feed.items === seen) return;
    seen = feed.items;
    pages.refresh();
  });
  const rows = createMemo((): TriageRow[] => {
    const read = addressRead();
    const { items } = listed();
    const current = read?.card === null && read.id !== null
      ? items.filter((card) => card.id !== read.id || (read.read !== null && card.version > read.read.version))
      : items;
    return rowsOf(current, read?.card ?? null);
  });
  const capped = (): boolean => listed().more && pages.items !== null;
  const visible = createMemo((): TriageRow[] => {
    const text = filter().trim().toLowerCase();
    if (text === "") return rows();
    return rows().filter((row) => redactText(row.card.title).toLowerCase().includes(text) || `${slugOf(row.card)}#${row.card.number}`.includes(text));
  });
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

  // ---- Selection ----
  const addressKey = createMemo((): string | null => {
    const item = props.item();
    return item === null ? null : `${item.slug}#${item.number}`;
  });
  // Each address change is a new visit: its own address read, and only its own pick.
  let readFor: string | null = null;
  createEffect(
    on(addressKey, (key) => {
      if (extraBusy) dropRead();
      readFor = null;
      setPickedId(key !== null && pick !== null && pick.key === key ? pick.id : null);
      pick = null;
      setVisit((n) => n + 1);
    }),
  );
  /** The address's item id this visit: the address read's, else the viewer's pick. */
  const addressId = (): string | null => addressRead()?.id ?? pickedId();
  /** The selected row: the address's item, by id. */
  const selected = createMemo((): TriageRow | null => {
    const id = addressId();
    return id === null ? null : (rows().find((row) => row.card.id === id) ?? null);
  });
  const selection = createMemo<{ visit: number; row: TriageRow; order: string[] } | null>((last) => {
    const mine = visit();
    const row = selected();
    if (row !== null) return { visit: mine, row, order: listIds() };
    return last?.visit === mine ? last : null;
  }, null);
  const paneRow = (): TriageRow | null => selection()?.row ?? null;
  const [draftsTick, setDraftsTick] = createSignal(0, { equals: false });
  onCleanup(onDraftsChanged(() => setDraftsTick(0)));
  const paneDirty = (): boolean => {
    draftsTick();
    return unsavedPlaces().some((place) => place === "a comment" || place === "a reply's files" || place === "a question to ask");
  };
  // The address read: once each visit, whatever the list holds, and again after a list read that does not list the item.
  createEffect(() => {
    const key = addressKey();
    const mine = visit();
    if (key === null || !ready()) return;
    const id = addressId();
    const listedNow = id !== null && listed().items.some((card) => card.id === id);
    const stamp = listedNow ? `${mine}` : `${mine} ${pages.gen}`;
    if (stamp === readFor) return;
    readFor = stamp;
    untrack(() => readExtra(key, mine));
  });
  /** The address's item was read and does not wait on the viewer (or is not readable). */
  const notListed = (): boolean => !addressFailed() && addressRead()?.card === null && selected() === null;
  /** The item whose panel reported its deletion: the pane says so (its form cannot send). */
  const [deletedId, setDeletedId] = createSignal<string | null>(null);
  /** By id: the rows are new objects on every read, the selection is not. */
  const selectedId = createMemo(() => selected()?.card.id ?? null);
  const activeDescendant = (): string | undefined => {
    const id = selectedId();
    return id !== null && rowById().has(id) ? `waiting-row-${id}` : undefined;
  };
  let gutter: HTMLUListElement | undefined;
  let filterInput: HTMLInputElement | undefined;
  /** The list's scroll when an item took the page (narrow), restored on the way back. */
  let listScroll = 0;
  /** Focus the panel once it mounts (Enter, or a move made from the panel). */
  let focusPane = false;
  /** The next selection keeps the list's scroll as it is (the move after the selected row left). */
  let keepScroll = false;
  const paneHasFocus = (): boolean => document.getElementById("item-panel")?.contains(document.activeElement) ?? false;
  const select = (row: TriageRow, toPane = paneHasFocus()): void => {
    const { key, hash } = rowAddress(row.card);
    pick = { key, id: row.card.id };
    // Narrow, the item takes the page: the focus goes with it. Opening it from the list adds a history
    // entry (Back returns to the list, at its scroll); a move from item to item replaces the entry.
    focusPane = toPane || narrow();
    if (narrow() && props.item() === null) {
      listScroll = gutter?.scrollTop ?? 0;
      setHash(hash);
    } else relocate(hash);
  };
  // The selected row left the list (its wait ended, or it moved): the next row takes the selection
  // (else the one above), at the same scroll. Nothing else overrides a selection.
  createEffect(() => {
    const last = selection();
    if (last === null || !notListed() || paneDirty() || parseUnifiedRoute(location.hash, "waiting")?.item === undefined) return;
    const ids = rowIds();
    const id = last.row.card.id;
    const visibleRows = rowById();
    const before = last.order.filter((candidate) => candidate === id || visibleRows.has(candidate));
    const next = nextAfter(before, id, ids);
    const row = next === null ? undefined : visibleRows.get(next);
    if (row === undefined) relocate("#/waiting");
    else {
      keepScroll = true;
      select(row, paneHasFocus() || document.activeElement === null || document.activeElement === document.body);
    }
  });
  const backToList = (): void => {
    if (narrow()) {
      setHash("#/waiting");
      return;
    }
    (visible().length === 0 ? filterInput : gutter)?.focus();
  };
  // Wide, with nothing selected: the first row, as Linear's Inbox, once every page is read (the feed's one
  // page is in board order). A link or a row the viewer picked meanwhile wins.
  createEffect(() => {
    const first = visible()[0];
    if (pages.items !== null && props.item() === null && first !== undefined && !narrow()) {
      const { key, hash } = rowAddress(first.card);
      pick = { key, id: first.card.id };
      relocate(hash);
    }
  });
  // Back to the list (narrow): its scroll as it was.
  createEffect(
    on(
      () => props.item() === null,
      (none) => {
        if (none && gutter !== undefined)
          queueMicrotask(() => {
            if (gutter === undefined) return;
            gutter.scrollTop = listScroll;
            gutter.focus({ preventScroll: true });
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
  const toPane = (): void => {
    focusPane = true;
    document.getElementById("item-panel")?.focus();
  };
  const onListKey = (e: KeyboardEvent): void => {
    // A control inside the list keeps its own keys (Enter on a button).
    if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing || (e.target instanceof Element && e.target !== e.currentTarget && e.target.closest("button, a, input") !== null)) return;
    const list = visible();
    const pick = (to: TriageRow | undefined): void => {
      if (to !== undefined && to.card.id !== selectedId()) select(to, false);
    };
    const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    const go: Record<string, () => void> = {
      ArrowDown: () => step(1),
      j: () => step(1),
      ArrowUp: () => step(-1),
      k: () => step(-1),
      Home: () => pick(list[0]),
      End: () => pick(list.at(-1)),
      Enter: toPane,
      o: toPane,
    };
    const run = go[key];
    if (run === undefined || e.shiftKey) return;
    e.preventDefault();
    if (!e.repeat) run();
  };
  /** Keeps the selected row where it is on screen when rows come in above it (a new wait). */
  let anchor: { id: string; top: number } | null = null;
  const rowEl = (id: string): HTMLElement | null => document.getElementById(`waiting-row-${id}`);
  const remember = (): void => {
    const id = selectedId();
    const el = id === null ? null : rowEl(id);
    anchor = id === null || el === null || gutter === undefined ? null : { id, top: el.offsetTop - gutter.scrollTop };
  };
  createEffect(
    on(visible, () => {
      const el = anchor === null ? null : rowEl(anchor.id);
      if (el !== null && anchor !== null && gutter !== undefined) gutter.scrollTop = el.offsetTop - anchor.top;
      remember();
    }),
  );
  createEffect(
    on(selectedId, (id) => {
      if (id !== null && !keepScroll) rowEl(id)?.scrollIntoView({ block: "nearest" });
      keepScroll = false;
      remember();
    }),
  );

  // ---- Boards and their stream ----
  const roles = manifest?.features.includes(BOARD_ROLES_FEATURE) ?? false;
  /** Each board's entry in its own root: dropping it releases its controller, bridge and listeners. */
  const entries = new Entries<Entry>(owner);
  const [boardsTick, setBoardsTick] = createSignal(0, { equals: false });
  let stream: EventStream | null = null;
  let position: string | null = null;
  const fresh = new Set<Entry>();
  /** Boards reset by a stream reset, until their new snapshot: their cursors are invalid. */
  const awaiting = new Set<Entry>();
  const taps = new Set<(event: EventEnvelope) => void>();
  const reloads = new Map<Entry, Set<() => void>>();
  const startStream = (): void => {
    if (stream !== null) position = stream.resumePoint;
    stream?.close();
    stream = null;
    const ready = [...entries.values()].filter((entry) => !entry.controller.isDisposed && !entry.controller.store.boardDeleted && entry.controller.store.cursor !== null && !awaiting.has(entry));
    let after = position;
    for (const entry of ready) {
      const cursor = entry.controller.store.cursor;
      if (cursor !== null && (after === null || (fresh.has(entry) && cursorSeq(cursor) < cursorSeq(after)))) after = cursor;
    }
    fresh.clear();
    if (ready.length === 0 || after === null) return;
    position = after;
    const presenceStream = props.presence !== null && props.inbox === null;
    stream = new EventStream({
      token: props.client.token,
      path: `/api/v1/events?${ready.map((entry) => `board=${encodeURIComponent(entry.id)}`).join("&")}`,
      after,
      presence: presenceStream,
      handlers: {
        ...(presenceStream && props.presence !== null ? props.presence.handlers : {}),
        connected: () => {
          if (presenceStream) props.presence?.handlers.connected();
          props.client.onStreamConnected?.();
        },
        event: (envelope) => {
          if (envelope.board !== undefined) entries.get(envelope.board)?.controller.applyEvent(envelope);
          props.waiting.applyBoardEvent(envelope);
          // Read the list again only for events that change it, for a row the view lists (any page, or read
          // on its own): a wait or a title changed, or the item was deleted or moved to another board.
          const data = (envelope.data ?? {}) as { item_id?: unknown; fields?: unknown };
          const touched = envelope.item ?? data.item_id;
          const fields = Array.isArray(data.fields) ? data.fields : [];
          const changesList = envelope.kind === "item_deleted" || envelope.kind === "item_board_changed" || (envelope.kind === "item_updated" && (fields.includes("waiting_on") || fields.includes("title")));
          // A new list read; the address item's read follows it when that read does not list the item.
          if (changesList && typeof touched === "string" && untrack(listIds).includes(touched)) pages.refresh();
          for (const tap of taps) {
            try { tap(envelope); } catch { /* A panel cannot interrupt the stream. */ }
          }
        },
        reset: () => {
          stream?.close();
          stream = null;
          position = null;
          fresh.clear();
          for (const entry of entries.values()) {
            awaiting.add(entry);
            void entry.controller.reset().catch(() => undefined);
          }
          // A reset discards everything (docs/ARCHITECTURE.md): the list, a read in flight, the feed's page and
          // the address read belong to the old timeline. The view shows fresh reads only; a new visit reads the address.
          pages.clear();
          feedFallback = false;
          dropRead();
          setExtra(null);
          setPickedId(null);
          readFor = null;
          setVisit((n) => n + 1);
          setPagesState("loading");
          setPagesTick(0);
          void feed.load();
          rereadAll();
        },
        state: setConn,
        unauthorized: props.onUnauthorized,
      },
    });
  };
  /** Reads the list again (one read at a time; a call meanwhile is one read after it); the address item's read follows it. */
  const rereadAll = (): void => pages.refresh();
  const connection = (): ConnectionState => {
    boardsTick();
    return entries.size === 0 ? "live" : conn();
  };
  let restartQueued = false;
  /** The board's entry, made (and loaded) the first time one of its items opens here. */
  const entryFor = (id: string): Entry =>
    entries.open(id, () => {
      const controller = new BoardController(props.client.rpc, id, { kind: "task", self: props.client.agent?.id ?? null, roles });
      const entry: Entry = { id, controller, view: bridge(controller.store) };
      let first = true;
      onCleanup(
        controller.onReloaded(() => {
          awaiting.delete(entry);
          fresh.add(entry);
          if (!first) {
            for (const reload of reloads.get(entry) ?? []) reload();
            rereadAll();
          }
          first = false;
          setBoardsTick(0);
          if (restartQueued) return;
          restartQueued = true;
          queueMicrotask(() => {
            restartQueued = false;
            startStream();
          });
        }),
      );
      onCleanup(() => controller.dispose());
      void controller.load().catch((error: unknown) => {
        if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
      });
      return entry;
    });
  // Boards that no row and not the pane use: their controller and their place in the stream go (bounded by the rows).
  createEffect(() => {
    const drop = boardsToDrop(entries.keys(), rows(), paneRow()?.card.board_id ?? null);
    if (drop.length === 0) return;
    untrack(() => {
      for (const id of drop) {
        const entry = entries.get(id);
        if (entry === undefined) continue;
        reloads.delete(entry);
        awaiting.delete(entry);
        fresh.delete(entry);
        entries.drop(id);
      }
      setBoardsTick(0);
      if (restartQueued) return;
      restartQueued = true;
      queueMicrotask(() => {
        restartQueued = false;
        startStream();
      });
    });
  });
  onCleanup(() => {
    stream?.close();
    entries.dropAll();
    clearTimeout(toastTimer);
  });

  // ---- The panel ----
  const [agents] = createResource(() => listAgents(props.client.rpc).catch(() => []));
  const [panelMount, setPanelMount] = createSignal(0);
  const [joining, setJoining] = createSignal(false);
  const prFeature = hasPullRequests(manifest);
  const attachmentTransport = hasAttachments(manifest)
    ? { upload: props.client.uploadAttachment.bind(props.client), download: props.client.downloadAttachment.bind(props.client) }
    : undefined;
  const panelKey = (): string | undefined => {
    const row = paneRow();
    return row === null || (row.card.id === deletedId() && !paneDirty()) ? undefined : `${row.card.board_id} ${row.card.number} ${panelMount()}`;
  };
  /** The pane's three writes that can end the wait outlive their panel (another row selected meanwhile). */
  const paneRpc = ((method, params, signal, meta) => props.client.rpc(method, params, method === "answer_wait" || method === "add_comment" || method === "clear_waiting" ? undefined : signal, meta)) as Rpc;

  return (
    <div class="app waiting-app">
      <header class="topbar">
        <Brand />
        <span class="crumb-sep" aria-hidden="true">
          /
        </span>
        <h1 class="board-name">Waiting on you</h1>
        <span class="spacer" />
        <WaitingEntry waiting={props.waiting} identity={props.identity} manifest={manifest} />
        <Show when={props.inbox}>{(inbox) => <InboxButton inbox={inbox()} />}</Show>
        <SignedIn agent={props.client.agent} identity={props.identity} />
        {/* No board opened yet: no stream of its own (the feed follows the inbox's). */}
        <Connection state={connection()} />
      </header>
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
          <div class="waiting-gutter-filter">
            <SearchField label="Filter" placeholder="Filter by title or ID" value={filter()} onInput={setFilter} testid="waiting-filter" ref={(el) => (filterInput = el)} />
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
            <Show when={visible().length > 0} fallback={<p class="muted waiting-gutter-note" data-testid="waiting-view-empty">{filter().trim() === "" ? "Nothing is waiting on you." : "No item matches the filter."}</p>}>
              <ul
                ref={gutter}
                class="waiting-rows"
                role="listbox"
                aria-label="Items waiting on you"
                tabindex="0"
                aria-activedescendant={activeDescendant()}
                data-testid="waiting-rows"
                onKeyDown={onListKey}
                onScroll={remember}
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
          <Show when={addressFailed()}>
            <div class="waiting-pane-note">
              <Button size="sm" testid="waiting-address-retry" onClick={() => {
                const key = addressKey();
                if (key !== null) readExtra(key, visit());
              }}>
                Retry
              </Button>
            </div>
          </Show>
          <Show when={notListed()}>
            <p class="muted waiting-pane-note" data-testid="waiting-not-listed">
              This item is not waiting on you.
              <Show when={addressRead()?.read}>
                {(read) => (
                  <>
                    {" "}
                    <a href={itemHash(read().board_id, read().kind, read().number)}>Open it on its board</a>
                  </>
                )}
              </Show>
            </p>
          </Show>
          <Show
            when={panelKey()}
            keyed
            fallback={
              <Show when={paneRow()?.card.id === deletedId()}>
                <p class="muted waiting-pane-note" data-testid="waiting-deleted">This item was deleted.</p>
              </Show>
            }
          >
            {(_key: string) => {
              const row = paneRow();
              if (row === null) return null;
              const card = row.card;
              const entry = entryFor(card.board_id);
              const store = entry.controller.store;
              const member = createMemo(() => {
                entry.view.board();
                return store.member;
              });
              const admin = createMemo(() => {
                entry.view.board();
                return store.admin;
              });
              const slug = (): string => slugOf(card);
              const order = (): string[] => visible().map((r) => r.card.id);
              return (
                <ItemPanel
                  number={card.number}
                  mount={panelMount()}
                  boardId={card.board_id}
                  addressBoard={card.board_id}
                  slug={slug}
                  estimateScale={() => {
                    entry.view.board();
                    return store.board()?.estimate_scale;
                  }}
                  kind={card.kind}
                  rpc={paneRpc}
                  self={props.client.agent?.id ?? null}
                  member={member}
                  membershipMark={() => store.membershipMark}
                  refusedNotMember={(mark) => entry.controller.refusedNotMember(mark)}
                  admin={admin}
                  refusedNotAdmin={(mark) => entry.controller.refusedNotAdmin(mark)}
                  pullRequests={prFeature}
                  dependencies={hasDependencies(manifest)}
                  due={manifest?.features.includes(ITEM_DUE_FEATURE) ?? false}
                  fields={manifest?.features.includes(ITEM_FIELDS_FEATURE) ?? false}
                  subscriptionLevels={hasSubscriptionLevels(manifest)}
                  waiting={waitingEntry(props.identity, manifest?.features ?? null) !== "hidden"}
                  account={props.identity}
                  ownerGuard={manifest?.features.includes(OWNER_GUARD_FEATURE) ?? false}
                  mentions={manifest?.features.includes(MENTIONS_FEATURE) ?? false}
                  relations={manifest?.features.includes(RELATIONS_FEATURE) ?? false}
                  crossBoardDependencies={manifest?.features.includes(CROSS_BOARD_DEPENDENCIES_FEATURE) ?? false}
                  boardSlug={(id) => feed.slug(id)}
                  features={manifest?.features}
                  attachmentQuota={manifest?.limits?.attachment_board_quota_bytes}
                  relocate={(to, number) => {
                    // Moved to another board: read the list again and follow it to its new address.
                    void feed.load();
                    pages.refresh();
                    pick = { key: `${to}#${number}`, id: card.id };
                    relocate(waitingItemHash(to, number));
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
                        else if (!(isApiError(e) && e.code === "forbidden")) notify(`Could not join board ${slug()}: ${e instanceof Error ? e.message : "error"}`);
                      },
                    );
                  }}
                  joining={joining}
                  label={(id) => store.label(id)}
                  labelsTick={() => {
                    boardsTick();
                    entry.view.labels();
                  }}
                  labelCatalog={() => store.labels()}
                  agents={() => agents()}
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
                  close={backToList}
                  layout="pane"
                  walk={{
                    key: () => selected()?.card.id ?? null,
                    order,
                    card: (id) => {
                      const r = rowById().get(id);
                      return r === undefined ? undefined : { key: id, go: () => select(r, true) };
                    },
                    open: (item) => item.go(),
                  }}
                  shown={(up) => {
                    if (!up || !focusPane) return;
                    focusPane = false;
                    document.getElementById("item-panel")?.focus();
                  }}
                  deleted={() => setDeletedId(card.id)}
                  remount={() => setPanelMount((n) => n + 1)}
                  onUnauthorized={props.onUnauthorized}
                />
              );
            }}
          </Show>
        </div>
      </div>
      <Show when={toast()}>
        <div class="toast" role="status" data-testid="toast">
          {redactText(toast() ?? "")}
        </div>
      </Show>
    </div>
  );
}
