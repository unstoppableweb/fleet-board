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
//   answer, reply, comment or Clear in this pane, only when the item's history
//   shows that this write ended the exact wait, its whole submission (files
//   too) settled, and a list read started after that no longer lists the item
//   (opening the next visible row, else `#/waiting`). Late work from an old
//   pane binding or list read never changes the selection or the focus.
// - A move to another board rebinds the pane there once nothing is unsaved or
//   in flight; a replaced store remounts it on a live controller.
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
import { BOARD_ROLES_FEATURE, type EventEnvelope, type ItemCard, type ItemKind, type Paged, type Rpc } from "../api/types";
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
type WaitChange = { field?: string; from?: { wait_id?: string; agent?: { id: string } }; to?: { wait_id?: string } | null; comment?: string };
type EndedRow = { card: ItemCard; mark?: "Answered" | "Cleared" };
const END_HISTORY_LIMIT = 8;
/** An event's `waiting_on` changes (a wait set, replaced or ended). */
const waitChanges = (data: unknown): WaitChange[] => {
  const changes = (data as { changes?: unknown } | null)?.changes;
  return Array.isArray(changes) ? (changes as WaitChange[]).filter((c) => c.field === "waiting_on") : [];
};
const eventVersion = (data: unknown): number => (data as { item?: { version?: number } } | null)?.item?.version ?? 0;

/** Find the first clear of the wait shown on the card, unless another wait became active since. */
function waitEnd(page: Paged<EventEnvelope>, wait: string, version: number): EventEnvelope | undefined {
  // Other events at the same version can appear without the event that cleared the wait.
  if (page.next !== undefined && !page.items.some(({ data }) => {
    const item = (data as { item?: { version?: number; wait_id?: string } } | null)?.item;
    if (item?.version === undefined) return false;
    return item.version <= version || (item.version === version + 1 &&
      (item.wait_id === wait || waitChanges(data).some(({ from, to }) => from?.wait_id === wait && to == null)));
  })) return;
  let end: EventEnvelope | undefined;
  for (const event of page.items.slice().reverse()) {
    if (eventVersion(event.data) <= version) continue;
    for (const { from, to } of waitChanges(event.data)) {
      if (to != null && (end !== undefined || to.wait_id !== wait || from?.wait_id !== wait)) return;
      if (end === undefined && from?.wait_id === wait && to == null) end = event;
    }
  }
  return end;
}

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
  const [endedRows, setEndedRows] = createSignal(new Map<string, EndedRow>());
  let previous = feed.items;
  let dropAfter: number | null = null;
  let historyReads = 0;
  const historyAbort = new AbortController();
  const queuedHistory: { valid: () => boolean; start: () => void; cancel: () => void }[] = [];
  const discardHistory = (): void => {
    for (let i = queuedHistory.length - 1; i >= 0; i--) {
      const read = queuedHistory[i];
      if (read !== undefined && (historyAbort.signal.aborted || !read.valid())) {
        queuedHistory.splice(i, 1);
        read.cancel();
      }
    }
  };
  const drainHistory = (): void => {
    while (historyReads < END_HISTORY_LIMIT && queuedHistory.length > 0) {
      const read = queuedHistory.shift()!;
      if (read.valid() && !historyAbort.signal.aborted) read.start();
      else read.cancel();
    }
  };
  onCleanup(() => { historyAbort.abort(); discardHistory(); });
  const waitHistory = (id: string, valid: () => boolean, priority = false): Promise<Paged<EventEnvelope>> => new Promise((resolve, reject) => {
    const read = { valid, cancel: () => reject(), start: () => {
      historyReads++;
      void props.client.rpc("item_history", { item: id, limit: 20, newest_first: true }, historyAbort.signal)
        .then(resolve, reject).finally(() => { historyReads--; drainHistory(); });
    } };
    if (priority) queuedHistory.unshift(read);
    else queuedHistory.push(read);
    drainHistory();
  });
  const stillPending = (row: EndedRow): boolean => untrack(endedRows).get(row.card.id) === row;
  const publishEnded = (rows: Map<string, EndedRow>): void => { setEndedRows(rows); discardHistory(); };
  const markedRow = (card: ItemCard, end: EventEnvelope): EndedRow => ({
    card, mark: end.actor === feed.self ? "Answered" : "Cleared",
  });
  const forget = (id: string): void => {
    const rows = untrack(endedRows);
    if (!rows.has(id)) return;
    const next = new Map(rows);
    next.delete(id);
    publishEnded(next);
  };
  const readEnd = async (row: EndedRow): Promise<void> => {
    const { card } = row;
    let end: EventEnvelope | undefined;
    try {
      const write = own;
      const page = await (write?.id === card.id && write.wait === card.wait_id ? write.history(row) : waitHistory(card.id, () => stillPending(row)));
      if (card.wait_id !== undefined) end = waitEnd(page, card.wait_id, card.version);
    } catch {
      // Keep only rows whose history proves the end of their wait.
    }
    if (historyAbort.signal.aborted || !stillPending(row)) return;
    if (end === undefined) forget(card.id);
    else publishEnded(new Map(untrack(endedRows)).set(card.id, markedRow(card, end)));
  };
  /** Active cards supersede older waits. Missing cards need history before they can show a mark. */
  const reconcile = (active: readonly Pick<ItemCard, "id" | "version">[], before: readonly ItemCard[] = [], proof?: EventEnvelope): void => {
    const prior = untrack(endedRows);
    if (prior.size === 0 && before.length === 0 && own === null) return;
    const rows = new Map(prior);
    for (const card of active) {
      const row = rows.get(card.id);
      if (row !== undefined && card.version > row.card.version) rows.delete(card.id);
      if (own?.id === card.id && card.version > own.version) setOwn(null);
    }
    const added: EndedRow[] = [];
    if (dropAfter === null && before.length > 0) {
      const present = new Set(active.map(({ id }) => id));
      const versions = new Map<string, number>();
      const addressed = untrack(addressRead)?.card;
      for (const cards of [feed.items, pages.items ?? [], addressed == null ? [] : [addressed]]) {
        for (const { id, version } of cards) versions.set(id, Math.max(versions.get(id) ?? 0, version));
      }
      for (const card of before) {
        if (card.wait_id === undefined || present.has(card.id) || pages.isDeleted(card.id) || (versions.get(card.id) ?? 0) > card.version) continue;
        const row = rows.get(card.id);
        if (row === undefined && rows.size >= PAGE_CAP * WAITING_PAGE) break;
        if (row !== undefined && (proof === undefined || row.mark !== undefined || row.card.wait_id !== card.wait_id || row.card.version !== card.version)) continue;
        const candidate = proof === undefined ? { card } : markedRow(card, proof);
        rows.set(card.id, candidate);
        if (proof === undefined) added.push(candidate);
      }
    }
    if (rows.size !== prior.size || added.length > 0 || proof !== undefined) publishEnded(rows);
    for (const row of added) void readEnd(row);
  };
  const updateEnded = (items: ItemCard[]): void => {
    const before = previous;
    previous = items;
    if (dropAfter !== null) {
      if (pages.gen > dropAfter) {
        dropAfter = null;
        publishEnded(new Map());
      }
      return;
    }
    // The inbox can refresh before the board event arrives, even on a board whose pane never opened.
    reconcile(items, before);
  };
  const resetEnds = (): void => {
    dropAfter = pages.started;
    setOwn(null);
    publishEnded(new Map([...untrack(endedRows)].filter(([, row]) => row.mark !== undefined)));
  };
  const pages = new WaitingPages(feed.rpc, (ok) => {
    if (ok) updateEnded(pages.items ?? []);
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
        resetEnds();
        pages.onInboxReset();
        dropRead();
        setExtra(null);
        readFor = null;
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
   * viewer: then it adds no row (and never removes a listed one).
   */
  type AddressRead = { visit: number; id: string | null; card: ItemCard | null };
  const [extra, setExtra] = createSignal<AddressRead | null>(null);
  const [failedVisit, setFailedVisit] = createSignal<number | null>(null);
  const [addressBusy, setAddressBusy] = createSignal(false);
  const addressFailed = (): boolean => failedVisit() === visit();
  /** The id of the row the viewer picked for this visit. */
  const [pickedId, setPickedId] = createSignal<string | null>(null);
  /** The open pane, keyed by item id alone: never cleared by stream events, resets or list reads. */
  const [pane, setPane] = createSignal<OpenPane | null>(null);
  const paneId = createMemo((): string | null => pane()?.id ?? null);
  /** Store replacements under the open pane (`remount`): a live controller for the same item. */
  const [paneGen, setPaneGen] = createSignal(0);
  /** The pane's binding: its item, its board (a move rebinds it) and its store generation. */
  const paneKey = createMemo((): string | null => {
    const p = pane();
    return p === null ? null : `${p.id} ${p.boardId} ${paneGen()}`;
  });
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
            setExtra({ visit: mine, id: item.id, card: null });
            setFailedVisit(null);
            return;
          }
          feed.readSlug(item.board_id);
          const card = item.waiting_on?.id === feed.self ? item : null;
          const prior = untrack(addressRead)?.card;
          const missing = card === null && prior?.id === item.id && prior.version < item.version ? [prior] : [];
          reconcile(item.waiting_on !== undefined ? [item] : [], missing);
          setExtra({ visit: mine, id: item.id, card });
          setFailedVisit(null);
        },
        (error: unknown) => {
          if (read !== generation) return;
          if (isApiError(error) && (error.code === "not_found" || error.code === "forbidden")) {
            setExtra({ visit: mine, id: addressId(), card: null });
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
    const fallback = pages.items === null && feedFallback;
    if (dropAfter === null) reconcile(seen, fallback ? previous : []);
    if (fallback) previous = seen;
    pages.refresh();
  });
  // The address read only adds a row. Ended rows keep their last waiting card until Refresh.
  const rows = createMemo((last: TriageRow[]): TriageRow[] => {
    const read = addressRead();
    const extraCard = read?.card ?? null;
    const add = extraCard !== null && !pages.isDeleted(extraCard.id) ? extraCard : null;
    const items = listed().items;
    const retained = endedRows();
    if (retained.size === 0) return rowsOf(items, add);
    const order = new Map(last.map(({ card }, index) => [card.id, index]));
    return rowsOf([...items, ...[...retained.values()].map(({ card }) => card)], add, order);
  }, []);
  const endedOf = (card: ItemCard): EndedRow | undefined => {
    const ended = endedRows().get(card.id);
    return ended?.card.wait_id === card.wait_id && ended?.card.version === card.version ? ended : undefined;
  };
  const open = createMemo(() => rows().filter(({ card }) => endedOf(card) === undefined));
  const capped = (): boolean => listed().more && pages.items !== null;
  // Rows keyed by item id: a read of the list (new card objects) updates each row in place, so its
  // node, hover and focus stay.
  const rowById = createMemo(() => new Map(rows().map((row) => [row.card.id, row])));
  const sameIds = (a: string[], b: string[]): boolean => a.length === b.length && a.every((id, i) => id === b[i]);
  const rowIds = createMemo(() => rows().map((row) => row.card.id), [], { equals: sameIds });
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
  /**
   * The viewer's own write in the pane that can end its wait (an answer, a comment or reply, or Clear): the
   * exact wait it acted on, the pane binding it belongs to, `proof` once the item's history shows that this
   * write ended that wait, and `after`, the list reads started when its whole submission settled.
   */
  type Own = { id: string; wait?: string; version: number; legacy?: { version: number; since?: number }; key: string; proof: boolean; after: number | null; history: (row?: EndedRow) => ReturnType<typeof waitHistory> };
  let own: Own | null = null;
  const [ownTick, setOwnTick] = createSignal(0, { equals: false });
  const setOwn = (next: Own | null): void => {
    own = next;
    discardHistory();
    setOwnTick(0);
  };
  // Each route address change is a new visit: its own address read, and only its own pick.
  let readFor: string | null = null;
  createEffect(
    on(addressKey, (key) => {
      if (extraBusy) dropRead();
      readFor = null;
      setOwn(null);
      setFailedVisit(null);
      const picked = key !== null && pick !== null && pick.key === key ? pick.card : null;
      pick = null;
      setPickedId(picked?.id ?? null);
      const nextVisit = untrack(visit) + 1;
      setVisit(nextVisit);
      if (key === null) {
        setPane(null);
      } else if (picked !== null) {
        setPane((current) => (current !== null && current.id === picked.id ? { ...current, boardId: picked.board_id, number: picked.number, visit: nextVisit } : { id: picked.id, boardId: picked.board_id, number: picked.number, kind: picked.kind, visit: nextVisit }));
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
    const ids = rowIds();
    if (ids.includes(id)) return { id, order: ids };
    return last?.id === id ? last : { id, order: [id] };
  }, null);
  const [draftsTick, setDraftsTick] = createSignal(0, { equals: false });
  onCleanup(onDraftsChanged(() => setDraftsTick(0)));
  /** The open pane's writes and uploads in flight (its item panel hands the count over). */
  let paneWork = (): number => 0;
  /** Any unsaved draft (every leave-scoped guard place), write or upload running in the pane. */
  const paneBusy = (): boolean => {
    draftsTick();
    return unsavedPlaces().length > 0 || paneWork() > 0;
  };
  /** The open item moved to another board: the pane rebinds there once nothing is unsaved or in flight. */
  const [moved, setMoved] = createSignal<{ id: string; to: string; number: number } | null>(null);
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
    if (paneId() !== null && moved()?.id === paneId()) return { testid: "waiting-moved", text: "This item moved to another board.", muted: true };
    if (paneId() !== null && paneId() === deletedId()) return { testid: "waiting-deleted", text: "This item was deleted.", muted: true };
    const shown = selected();
    if ((addressRead()?.card === null && shown === null) || (shown !== null && endedOf(shown.card)?.mark !== undefined)) {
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
    if (rows().length > 0 && gutter !== undefined && gutter.isConnected) gutter.focus({ preventScroll });
  };
  const select = (row: TriageRow, toPane = paneHasFocus()): void => {
    if (row.card.id === paneId()) {
      if (toPane) toPaneFocus();
      return;
    }
    if (paneWork() > 0) return;
    const { key, hash } = rowAddress(row.card);
    pick = { key, card: row.card };
    // Narrow, the item takes the page: the focus goes with it. Opening it from the list adds a history
    // entry (Back returns to the list); a move from item to item replaces the entry.
    focusPane = toPane || narrow();
    if (narrow() && props.item() === null) {
      setHash(hash);
    } else relocate(hash);
  };
  // Advance ONLY on proof that the viewer's own write in this pane ended the exact wait, once its whole
  // submission settled and a list read that started after that no longer lists the item. Never on an external
  // change, a reset's old rows, an old pane binding, or a new wait on the same item.
  createEffect(() => {
    ownTick();
    pagesTick();
    const mine = own;
    if (mine === null) return;
    // Another binding, or a new wait on the item (a list read shows it): this write can no longer move the pane.
    if (paneKey() !== mine.key || pages.items?.some((card) => card.id === mine.id && (card.wait_id !== mine.wait || (mine.legacy !== undefined && card.waiting_since !== mine.legacy.since)))) return setOwn(null);
    if (paneBusy()) return;
    // The write's own control can go with its form: the focus goes to the pane, never the page body.
    if (document.activeElement === document.body) document.getElementById("item-panel")?.focus({ preventScroll: true });
    const order = paneOrder();
    if (!mine.proof || order === null || order.id !== mine.id || parseUnifiedRoute(location.hash, "waiting")?.item === undefined) return;
    if (mine.after === null) {
      mine.after = pages.started;
      refresh();
      const key = addressKey();
      if (key !== null && addressRead()?.card?.id === mine.id) readExtra(key, visit());
      return;
    }
    if (pages.gen <= mine.after) return;
    setOwn(null);
    // Listed again: a new wait on the viewer; the pane stays.
    if (pages.items?.some((card) => card.id === mine.id)) return;
    const id = mine.id;
    const ids = open().map((row) => row.card.id);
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
  createEffect(() => {
    const m = moved();
    if (m === null || paneBusy()) return;
    setMoved(null);
    if (untrack(paneId) !== m.id) return;
    const card = untrack(rowById).get(m.id)?.card;
    pick = { key: `${m.to}#${m.number}`, card: card ? { ...card, board_id: m.to, number: m.number } : { id: m.id, board_id: m.to, number: m.number, kind: untrack(pane)?.kind ?? "task" } };
    focusPane = paneHasFocus();
    relocate(waitingItemHash(m.to, m.number));
  });
  // An address the pane cannot show yet (loading, failed, not waiting): Back to the list, and Escape.
  const onEscape = (e: KeyboardEvent): void => {
    if (e.key === "Escape" && !e.defaultPrevented && props.item() !== null && paneId() === null) setHash("#/waiting");
  };
  document.addEventListener("keydown", onEscape);
  onCleanup(() => document.removeEventListener("keydown", onEscape));
  // Wide, with nothing selected: the first row, as Linear's Inbox, once every page is read (the feed's one
  // page is in board order). A link or a row the viewer picked meanwhile wins.
  createEffect(() => {
    const first = open()[0];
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
  const walkRows = () => rows().filter(({ card }) => endedOf(card) === undefined || card.id === selectedId());
  const step = (by: number): void => {
    const list = walkRows();
    const at = list.findIndex((row) => row.card.id === selectedId());
    const to = list[at < 0 ? 0 : Math.min(list.length - 1, Math.max(0, at + by))];
    if (to !== undefined && to.card.id !== selectedId()) select(to, false);
  };
  const onListKey = (e: KeyboardEvent): void => {
    // A control inside the list keeps its own keys (Enter on a button).
    if (e.metaKey || e.ctrlKey || e.altKey || e.isComposing || (e.target instanceof Element && e.target !== e.currentTarget && e.target.closest("button, a, input") !== null)) return;
    const list = open();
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
    poll: true,
    onState: setConn,
    onUnauthorized: props.onUnauthorized,
    onEvent: (envelope) => {
      props.waiting.applyBoardEvent(envelope);
      // Read the list again only for events that change it: a deletion (tombstoned immediately),
      // a move to another board, or a wait or title change on a listed row.
      const data = (envelope.data ?? {}) as { item_id?: unknown; fields?: unknown };
      const touched = envelope.item ?? data.item_id;
      const wasListed = typeof touched === "string" && untrack(rowById).has(touched);
      if (envelope.kind === "item_deleted" && typeof touched === "string") {
        pages.noteDeleted(touched);
        previous = previous.filter((card) => card.id !== touched);
        forget(touched);
        if (untrack(addressRead)?.card?.id === touched) setExtra((prev) => (prev === null ? null : { ...prev, card: null }));
        if (untrack(paneId) === touched) setDeletedId(touched);
        setPagesTick(0);
        if (pages.busy || wasListed) pages.refresh();
        return;
      }
      if (typeof touched === "string" && waitChanges(envelope.data).some(({ from, to }) => to != null && (from == null || to.wait_id !== from.wait_id))) {
        reconcile([{ id: touched, version: eventVersion(data) }]);
      }
      const fields = Array.isArray(data.fields) ? data.fields : [];
      const changesList = envelope.kind === "item_board_changed" || (envelope.kind === "item_updated" && (fields.includes("waiting_on") || fields.includes("title")));
      if (changesList && wasListed) pages.refresh();
    },
    onReset: () => {
      // A board-stream reset touches the list only; the mounted pane stays untouched.
      pages.clear();
      resetEnds();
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
  /** Proof from the item's history: the viewer's own event of this write ended exactly that wait. */
  const prove = (mine: Own, written: { cursor: string; comment?: { id: string }; item?: ItemCard }): void => {
    const settle = (end?: EventEnvelope): void => {
      if (own !== mine) return;
      const address = untrack(addressRead);
      const card = address?.card;
      if (address !== null && card?.id === mine.id && card.wait_id === mine.wait && !pages.items?.some(({ id }) => id === mine.id)) {
        if (end !== undefined && eventVersion(end.data) > card.version) {
          reconcile([], [card], end);
          setExtra({ ...address, card: null });
        } else if (written.item?.id === card.id && written.item.version > card.version && written.item.waiting_on?.id !== feed.self) {
          setExtra({ ...address, card: null });
        }
      }
      if (end === undefined) return setOwn(null);
      mine.proof = true;
      setOwnTick(0);
    };
    void mine.history().then(
      (page) => {
        if (own !== mine) return;
        const events = mine.wait === undefined ? page.items : [waitEnd(page, mine.wait, mine.version)];
        const ended = events.find((e) => e?.actor === feed.self && waitChanges(e.data).some((c) => {
          if (mine.legacy !== undefined) {
            // A plain legacy wait has no id. Its clearing event advances its card by one version.
            return c.from?.agent?.id === e.actor && c.from?.wait_id === undefined && c.to == null &&
              c.comment !== undefined && c.comment === written.comment?.id && eventVersion(e.data) === mine.legacy.version + 1;
          }
          return e.cursor === written.cursor || (c.comment !== undefined && c.comment === written.comment?.id);
        }));
        settle(ended);
      },
      () => settle(),
    );
  };
  /** The pane's three writes that can end the wait outlive their panel (another row selected meanwhile). */
  const paneRpc = ((method, params, signal, meta) => {
    const ends = method === "answer_wait" || method === "add_comment" || method === "clear_waiting";
    const result = props.client.rpc(method, params, ends ? undefined : signal, meta);
    const p = untrack(pane);
    const key = untrack(paneKey);
    // The exact wait it acts on: its own `wait`, else the item's live card on its board, else its row.
    const target = params as { wait?: string; if_version?: number };
    const row = p === null ? undefined : untrack(rowById).get(p.id)?.card;
    const current = p === null ? undefined : entries.get(p.boardId)?.controller.store.card(p.id);
    const wait = target.wait ?? current?.wait_id ?? row?.wait_id;
    const card = current?.waiting_on?.id === feed.self && current.wait_id === wait ? current : row;
    const legacy = wait === undefined && method === "add_comment" && card?.waiting_on?.id === feed.self
      ? { version: target.if_version ?? card.version, since: card.waiting_since }
      : undefined;
    if (ends && p !== null && key !== null && (wait !== undefined || legacy !== undefined) && row !== undefined && card !== undefined) {
      // The row's mark and the pane's advance can use the same history read.
      let history: ReturnType<typeof waitHistory> | undefined;
      let marked: EndedRow | undefined;
      const afterWrite = () => waitHistory(p.id, () => own === mine || (marked !== undefined && stillPending(marked)), own === mine);
      const mine: Own = { id: p.id, wait, version: card.version, legacy, key, proof: false, after: null, history: (candidate) => {
        if (candidate !== undefined) marked = candidate;
        return (history ??= result.then(afterWrite, afterWrite));
      } };
      setOwn(mine);
      void result.then(
        (written) => prove(mine, written as Parameters<typeof prove>[1]),
        () => own === mine && setOwn(null),
      );
    }
    return result;
  }) as Rpc;

  return (
    <div class="app waiting-app">
      <Topbar client={props.client} identity={props.identity} title="Waiting on you" waiting={props.waiting} inbox={props.inbox} connection={connection()} />
      <div class="waiting-view" data-testid="waiting-view" data-open={props.item() !== null ? "true" : undefined}>
        <section class="waiting-gutter" aria-label="Waiting on you">
          <div class="waiting-gutter-head">
            <h2>Waiting on you</h2>
            {"\n\n"}
            <span class="muted" data-testid="waiting-view-count">
              {countText({ items: open(), more: listed().more })}
            </span>
            {"\n\n"}
            <span class="spacer" />
            <Button size="sm" testid="waiting-refresh" onClick={() => { dropAfter = pages.started; refresh(); }}>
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
            <Show when={rows().length > 0} fallback={<p class="muted waiting-gutter-note" data-testid="waiting-view-empty">Nothing is waiting on you.</p>}>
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
                    const mark = (): EndedRow["mark"] => endedOf(row().card)?.mark;
                    const metadata = (): string | undefined => {
                      const questions = row().card.waiting_questions?.length ?? 0;
                      return mark() ?? (questions > 0 ? questionCount(questions) : undefined);
                    };
                    const slug = createMemo(() => redactText(slugOf(row().card)));
                    return (
                      <li
                        id={`waiting-row-${row().card.id}`}
                        role="option"
                        class="waiting-row"
                        classList={{ "waiting-row-ended": mark() !== undefined }}
                        data-mark={mark()}
                        aria-selected={selectedId() === row().card.id}
                        data-testid="waiting-row"
                        data-ref={`${slug()}#${row().card.number}`}
                        onClick={() => select(row(), false)}
                      >
                        {/* A blank line separates blocks when a reader joins their text. */}
                        {"\n\n"}
                        {/* Line 1: the title takes the width; the board's slug gives way first, "#n" never. */}
                        <span class="waiting-row-line">
                          <span class="waiting-row-title">{redactText(row().card.title)}</span>
                          {/* Keep a visible boundary after normalization. */}
                          {" · "}
                          <span class="find-ref waiting-row-ref">
                            <span class="waiting-row-slug">{slug()}</span>
                            <span class="waiting-row-number">#{row().card.number}</span>
                          </span>
                        </span>
                        {"\n\n"}
                        <span class="waiting-row-line">
                          <span class="waiting-row-meta">
                            <span class="waiting-row-asker">{askedBy(row().card) === null ? "asked" : redactText(`@${askedBy(row().card)}`)}</span>
                            <Show when={metadata()}>
                              {(text) => <>{" · "}<span class="waiting-row-mark">{text()}</span></>}
                            </Show>
                          </span>
                          <span class="waiting-row-age muted">
                            <Show when={row().card.waiting_since}>{(since) => <> · {ago(since(), minuteNow())}</>}</Show>
                          </span>
                        </span>
                        {"\n\n"}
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
          <Show when={props.item() !== null && paneId() === null}>
            <Button size="sm" testid="waiting-back" onClick={() => setHash("#/waiting")}>
              Back to the list
            </Button>
          </Show>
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
          {/* Keyed by the binding: stream resets, list reads and external wait changes keep the pane mounted; a move
              (once nothing is unsaved) rebinds it, and a replaced store remounts it. */}
          <Show when={paneKey()} keyed>
            {(_key: string) => {
              const opened = untrack(pane);
              if (opened === null) return null;
              const id = opened.id;
              const entry = entryFor(opened.boardId);
              const order = (): string[] => walkRows().map((r) => r.card.id);
              return (
                <MultiBoardItemPanel
                  client={props.client}
                  identity={props.identity}
                  entry={entry}
                  stream={stream}
                  state={panelState}
                  number={opened.number}
                  mount={untrack(paneGen)}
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
                    // Moved to another board: read the list again; the pane rebinds there once nothing is unsaved.
                    refresh();
                    setMoved({ id, to, number });
                  }}
                  close={backToList}
                  layout="pane"
                  busy={(count) => (paneWork = count)}
                  walk={{
                    key: () => selected()?.card.id ?? null,
                    order,
                    anchorOnly: () => {
                      const row = selected();
                      return row !== null && endedOf(row.card) !== undefined;
                    },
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
                  remount={() => {
                    focusPane = paneHasFocus();
                    setPaneGen((n) => n + 1);
                  }}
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
