import { createEffect, createMemo, createResource, createSignal, For, mapArray, onCleanup, Show, untrack, type Accessor, type JSX } from "solid-js";
import { countEdits, registerDraft, relocate } from "../navGuard";
import { errorReason, isApiError, type ApiClient } from "../api/client";
import { createBoardSlugs } from "./boardSlugs";
import { EventStream, type ConnectionState } from "../api/sse";
import { BOARD_ROLES_FEATURE, CROSS_BOARD_DEPENDENCIES_FEATURE, ITEM_DUE_FEATURE, ITEM_FIELDS_FEATURE, MENTIONS_FEATURE, OWNER_ACTIVITY_FEATURE, OWNER_GUARD_FEATURE, RELATIONS_FEATURE, type Agent, type Board, type EventEnvelope, type ItemCard, type ItemKind, type Label, type Position, type StatusCategory, type StatusId } from "../api/types";
import { attachDnd } from "../dnd/dnd";
import { boardHash, hashQuery, itemHash, parseRoute, settingsHash, withQuery } from "../route";
import type { KnownCard, PaletteKit, PaletteProvider } from "../search/providers";
import { SearchField } from "../ui/SearchField";
import { Button } from "../ui/Button";
import { Notice } from "../ui/Notice";
import { Tooltip } from "../ui/Tooltip";
import { GearIcon } from "../ui/icons";
import { itemOpener, type Openable } from "./itemOpener";
import { createViewSearch, modalOpen } from "../search/viewSearch";
import { readPreference, readSettings, writePreference, writeSettings, type Settings } from "../settings";
import { listAgents } from "../store/agents";
import { BoardController } from "../store/controller";
import { bridge } from "./bridge";
import { Column } from "./Column";
import type { InboxUi } from "./Inbox";
import type { WaitingUi } from "./Waiting";
import { waitingEntry, type Identity } from "../session";
import { allowsBoardSelfJoin, allowsBoardSelfJoinAfterRefusal, boardMembershipGuidance, hasActivity, hasAttachments, hasDependencies, hasSubscriptionLevels } from "../features";
import { FindPr, hasPullRequests } from "./PullRequests";
import { filtersActive, matchesFilters, sortByActivity, STALE_OPTIONS, STATUS_CATEGORIES, type CardFilters } from "../filters";
import { minuteNow } from "./clock";
import { parsePrFilter } from "../pullRequests";
import { createToast, Topbar, TopbarMore } from "./Topbar";
import type { MenuItem } from "../ui/Menu";
import { lazyPanel } from "./lazy";
import { propertyPicker, propertyShortcuts } from "./properties";
import { keyLabel, QUICK_OPEN, registerShortcut, shortcutKey } from "../ui/shortcuts";
import { PresenceDot, type PresenceUi } from "./Presence";
import { ROW, type BoardCtx } from "./context";
import { dismissOutside } from "../ui/dismiss";
import { redactText, tokenTableSettled } from "../safeLinks";
import { replaceAddress, setHash } from "../egress";

const Palette = lazyPanel(() => import("../search/Palette").then((m) => m.Palette), "quick open");
const ListView = lazyPanel(() => import("./ListView").then((m) => m.default), "the list");
const MembersPanel = lazyPanel(() => import("./Members").then((m) => m.MembersPanel), "the members");
/** The board settings page (`#/b/<slug>/settings`), loaded the first time it opens. */
const BoardSettings = lazyPanel(() => Promise.all([import("./BoardSettings"), tokenTableSettled()]).then(([m]) => m.default), "the board settings");
/** The board activity panel, loaded the first time it opens. */
const BoardActivityPanel = lazyPanel(() => import("./BoardActivity").then((m) => m.default), "the board activity");
/** The "New task" / "New project" form, loaded the first time it opens. */
const CreateItemForm = lazyPanel(() => import("./CreateItemForm").then((m) => m.default), "the form");
/**
 * The item panel, loaded the first time a card (or an item link) opens:
 * the board, its cards and counts render without it.
 */
export const ItemPanel = lazyPanel(() => import("./ItemPanel").then((m) => m.ItemPanel), "the item");
/** The Markdown renderer (parser and DOM builder), loaded when instructions first show: it isn't needed for the first paint. */
const Markdown = lazyPanel(() => import("./Markdown").then((m) => m.Markdown), "the instructions");

const CATEGORY_NAME: Record<string, string> = { backlog: "Backlog", queued: "Queued", active: "Active", review: "Review", blocked: "Blocked", done: "Done" };

/**
 * A board's orchestration instructions: markdown, rendered as DOM with raw
 * HTML shown as text and links only for http(s) and mailto (`Markdown`).
 */
export function InstructionsText(props: { text: string }): JSX.Element {
  return (
    <Show when={props.text.trim() !== ""} fallback={<p class="muted">This board has no instructions yet.</p>}>
      <Markdown text={props.text} class="instructions-text" testid="instructions-text" />
    </Show>
  );
}

/** The header's settings menu: per-viewer preferences (`settings.ts`). */
function SettingsMenu(props: { settings: Accessor<Settings>; change: (next: Settings) => void }): JSX.Element {
  const [open, setOpen] = createSignal(false);
  let root: HTMLDivElement | undefined;
  let toggle: HTMLButtonElement | undefined;
  createEffect(() => {
    if (!open()) return;
    dismissOutside(root, () => setOpen(false));
  });
  return (
    <div
      class="settings"
      ref={root}
      onKeyDown={(e) => {
        // Esc closes the menu and focus goes back to its toggle.
        if (e.key === "Escape" && open()) {
          e.preventDefault();
          e.stopPropagation();
          setOpen(false);
          toggle?.focus();
        }
      }}
    >
      <button
        ref={toggle}
        type="button"
        class="tool"
        data-testid="settings-toggle"
        aria-expanded={open()}
        aria-controls="settings-menu"
        onClick={() => setOpen(!open())}
      >
        Preferences
      </button>
      <Show when={open()}>
        <div class="settings-menu" id="settings-menu" role="group" aria-label="Preferences" data-testid="settings-menu">
          <label class="setting">
            <input
              type="checkbox"
              data-testid="setting-drop-message"
              checked={props.settings().dropMessage}
              onChange={(e) => props.change({ ...props.settings(), dropMessage: e.currentTarget.checked })}
            />
            <span>Ask for a message when I move a card to another column</span>
          </label>
        </div>
      </Show>
    </div>
  );
}

/** A drop waiting for its optional message. */
export interface PendingDrop {
  task: string;
  status: string;
  position: Position;
  label: string;
  to: string;
}

export function DropMessage(props: { drop: PendingDrop; hidden?: boolean; confirm: (message: string) => void; cancel: () => void }): JSX.Element {
  const [message, setMessage] = createSignal("");
  // A move message typed and not sent asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a move message", () => message().trim() !== ""));
  let text: HTMLTextAreaElement | undefined;
  createEffect(() => { if (!props.hidden) text?.focus(); });
  return (
    <div class="dialog-backdrop" hidden={props.hidden} inert={props.hidden}>
      <form
        ref={countEdits}
        class="dialog"
        role="dialog"
        aria-modal={props.hidden ? undefined : "true"}
        aria-labelledby="drop-message-title"
        data-testid="drop-message"
        onSubmit={(e) => {
          e.preventDefault();
          if (!props.hidden) props.confirm(message());
        }}
        onKeyDown={(e) => {
          if (props.hidden) return;
          if (e.key === "Escape") {
            e.preventDefault();
            props.cancel();
          } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
            e.preventDefault();
            props.confirm(message());
          }
        }}
      >
        <h2 id="drop-message-title">
          {redactText(`Move ${props.drop.label} to ${props.drop.to}`)}
        </h2>
        <textarea
          ref={text}
          class="editor"
          data-testid="drop-message-text"
          aria-label="Message (optional, markdown)"
          rows={4}
          maxLength={4096}
          placeholder="Why it moved (optional)"
          value={message()}
          onInput={(e) => setMessage(e.currentTarget.value)}
        />
        <div class="editor-actions">
          <span class="muted">Kept in the item's history and sent to its subscribers.</span>
          <span class="spacer" />
          <button type="button" class="tool" data-testid="drop-message-cancel" onClick={() => props.cancel()}>
            Cancel
          </button>
          <button type="submit" class="primary" data-testid="drop-message-move">
            Move
          </button>
        </div>
      </form>
    </div>
  );
}

export function BoardView(props: {
  slug: string;
  kind: ItemKind;
  /** The number of the item whose detail panel the route opens, if any. */
  item: Accessor<number | null>;
  /** The settings section the route opens instead of the columns ("" for the first), null for none. */
  settings?: Accessor<string | null>;
  /** The board's slug differs from the route's (a rename, or an old slug resolved by its alias): App keeps this view's key for it. */
  onSlug?: (slug: string) => void;
  client: ApiClient;
  /** Who the session is signed in as (`session.ts`). */
  identity: Identity;
  inbox: InboxUi | null;
  /** The session's presence cache (manifest feature `presence`), null without. */
  presence?: PresenceUi | null;
  /** "Waiting on you" (manifest `item.waiting`); null or absent without it. */
  waiting?: WaitingUi | null;
  onUnauthorized: () => void;
}): JSX.Element {
  const kind = props.kind;
  const manifestAllowsSelfJoin = allowsBoardSelfJoin(props.client.manifest?.features);
  const [selfJoinAllowed, setSelfJoinAllowed] = createSignal(manifestAllowsSelfJoin);
  const [unavailable, setUnavailable] = createSignal(false);
  const [retrying, setRetrying] = createSignal(false);
  const presence = props.presence ?? null;
  const section = (): string | null => props.settings?.() ?? null;
  const settingsOpen = (): boolean => section() !== null;
  const controller = new BoardController(props.client.rpc, props.slug, {
    kind,
    self: props.client.agent?.id ?? null,
    roles: props.client.manifest?.features.includes(BOARD_ROLES_FEATURE) ?? false,
    projectList: kind === "task",
    onUnavailable: manifestAllowsSelfJoin ? undefined : () => {
      closeStream();
      setError(null);
      setUnavailable(true);
    },
  });
  const store = controller.store;
  const view = bridge(store);
  const [conn, setConn] = createSignal<ConnectionState>("connecting");
  const [loaded, setLoaded] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const { notify, view: toast, dispose: disposeToast } = createToast();
  const [announcement, setAnnouncement] = createSignal("");
  const [dragging, setDragging] = createSignal<string | null>(null);
  const [labelFilter, setLabelFilter] = createSignal("");
  /** "" for every task, "none" for tasks without a project, else a `prj_…` id. */
  const [projectFilter, setProjectFilter] = createSignal("");
  /** The PR filter's text: a reference (either form) or `owner/repo`; parsed below. */
  const [prFilterText, setPrFilterText] = createSignal("");
  /** "" for every status category, else one category (the card's `status_category`, else its status's). */
  const [categoryFilter, setCategoryFilter] = createSignal<StatusCategory | "">("");
  /** The omni-search's text: filters the cards in place, kept in the address as `?q=`. */
  const { query, setQuery, queryFilter, notice: searchNotice } = createViewSearch(() => settingsOpen() || deleted() || unavailable());
  const [paletteOpen, setPaletteOpen] = createSignal(false);
  let searchField: HTMLInputElement | undefined;
  const prFeature = hasPullRequests(props.client.manifest);
  const prFilter = createMemo(() => (kind === "task" && prFeature ? parsePrFilter(prFilterText()) : null));
  const prFilterInvalid = (): boolean => prFilterText().trim() !== "" && prFilter() === null;
  /** Cards carry `owner_active_at` (manifest feature `item.owner_activity`): the stale filter and the activity sort. */
  const ownerActivity = props.client.manifest?.features.includes(OWNER_ACTIVITY_FEATURE) ?? false;
  /** The stale filter's threshold in milliseconds (0: off). */
  const [staleFilter, setStaleFilter] = createSignal(0);
  const [sortMode, setSortMode] = createSignal<"rank" | "activity">("rank");
  const sortedByActivity = (): boolean => ownerActivity && sortMode() === "activity";
  const [showInstructions, setShowInstructions] = createSignal(false);
  /** The board activity panel (manifest feature `activity`). */
  const activityFeature = hasActivity(props.client.manifest);
  /** File attachments (manifest feature `attachments`): the panel's section, chips and the Files filter. */
  const attachmentTransport = hasAttachments(props.client.manifest)
    ? {
        upload: props.client.uploadAttachment.bind(props.client),
        download: props.client.downloadAttachment.bind(props.client),
      }
    : undefined;
  const [showActivity, setShowActivity] = createSignal(false);
  const [showMembers, setShowMembers] = createSignal(false);
  const [joining, setJoining] = createSignal(false);
  const [settings, setSettings] = createSignal<Settings>(readSettings());
  const [pendingDrop, setPendingDrop] = createSignal<PendingDrop | null>(null);
  /** The open create form, and the column whose "+" opened it. */
  const [creating, setCreating] = createSignal<{ preset?: StatusId } | null>(null);
  /** Bumped to mount a fresh item panel (its controller found another store on a reload). */
  const [panelMount, setPanelMount] = createSignal(0);
  /** Board-stream listeners besides the controller (the item panel). */
  const taps = new Set<(event: EventEnvelope) => void>();
  /** Listeners for reloads after the first snapshot (the item panel re-reads its item). */
  const reloads = new Set<() => void>();
  /** Task relations (manifest feature `item.relations`): the panel's section; the card chip shows whenever a card carries one. */
  const relationsFeature = props.client.manifest?.features.includes(RELATIONS_FEATURE) ?? false;
  /** Other boards' slugs, for links to related tasks there (read once per board). */
  const boardSlug = createBoardSlugs(props.client.rpc, () => {
    view.board();
    const b = store.board();
    return b === null ? null : { id: b.id, slug: b.slug };
  });
  let stream: EventStream | null = null;

  const filters = (): CardFilters => ({ label: labelFilter(), project: projectFilter(), pr: prFilter(), category: categoryFilter(), staleMs: ownerActivity ? staleFilter() : 0 });
  const filtering = (): boolean => filtersActive(filters()) || query().trim() !== "";
  const boardSlugNow = (): string => store.board()?.slug ?? props.slug;
  const labelName = (id: string): string | undefined => store.label(id)?.name;
  // The stale filter reads the shared minute clock, so cards turn stale as time passes.
  const matches = (card: ItemCard): boolean => {
    const current = filters();
    if (!matchesFilters(card, current, (current.staleMs ?? 0) > 0 ? minuteNow() : Date.now(), (status) => store.status(status)?.category)) return false;
    // Until the filter's chunk arrives (a moment, once), the query hides nothing.
    const f = queryFilter();
    if (f === null) return true;
    // Label names match: a renamed label re-runs the filter.
    view.labels();
    return f(card, boardSlugNow(), labelName);
  };

  const rawIds = (status: StatusId): readonly string[] => {
    const all = store.columnIds(status);
    const shown = filtering()
      ? all.filter((id) => {
          const card = store.card(id);
          return card !== undefined && matches(card);
        })
      : all;
    return sortedByActivity() ? sortByActivity(shown, (id) => store.card(id)) : shown;
  };

  const ctx: BoardCtx = {
    controller,
    store,
    view,
    kind,
    presence,
    get selfJoinAllowed() { return selfJoinAllowed(); },
    unavailable,
    create: (status) => openCreate(status),
    pickPriority: (id, anchor) => picker.pick("priority", ctx, id, anchor),
    rpc: props.client.rpc,
    self: props.client.agent?.id ?? null,
    notify: (text) => notify(text),
    slug: () => {
      view.board();
      return store.board()?.slug ?? props.slug;
    },
    boardSlug,
    dragging,
    filtering,
    allEmpty: () => noMatches(),
    sortedByActivity,
    ids: (status) => columnIds().find((c) => c.id === status)?.ids() ?? rawIds(status),
  };

  const picker = propertyPicker((text) => notify(text), () => props.onUnauthorized(), (status) => ctx.ids(status), unavailable);
  onCleanup(propertyShortcuts(picker, (id) => (!unavailable() && store.card(id) ? ctx : undefined)));

  const fail = (e: unknown): void => {
    if (isApiError(e) && e.code === "unauthorized") return props.onUnauthorized();
    if (isApiError(e) && e.code === "not_found") setError(`No board named “${props.slug}”.`);
    else setError(e instanceof Error ? e.message : String(e));
  };

  let untrackStream = (): void => undefined;
  const closeStream = (): void => {
    stream?.close();
    untrackStream();
    stream = null;
  };
  const startStream = (cursor: string): void => {
    closeStream();
    if (store.boardDeleted || controller.isDisposed) return;
    const board = store.board();
    if (!board) return;
    stream = new EventStream({
      token: props.client.token,
      board: board.id,
      resetOnSelectorNotFound: true,
      after: cursor,
      poll: (after, limit, signal) => props.client.rpc("events_after", { after, boards: [board.id], limit, budgeted: true }, signal),
      // Presence frames are global, so one stream per session carries them:
      // the inbox stream, or this one when the session has no inbox.
      presence: presence !== null && props.inbox === null,
      handlers: {
        ...(presence !== null && props.inbox === null ? presence.handlers : {}),
        connected: () => {
          if (presence !== null && props.inbox === null) presence.handlers.connected();
          props.client.onStreamConnected?.();
        },
        event: (envelope) => {
          controller.applyEvent(envelope);
          props.waiting?.applyBoardEvent(envelope);
          for (const tap of taps) {
            try { tap(envelope); } catch { /* A panel cannot interrupt the board's stream. */ }
          }
        },
        reset: () => void controller.reset().catch(fail),
        state: setConn,
        unauthorized: props.onUnauthorized,
      },
    });
    // Disposing the controller closes its stream too.
    untrackStream = controller.track(stream);
  };

  // A former duplicate reopened by a drag: the relation is cleared, and edges its marks moved stay moved.
  const offMoved = controller.onMoved((written) => {
    const cleared = written.cleared_relation;
    if (cleared?.canonical === undefined) return;
    const of = cleared.canonical;
    const ref = of.board_id === store.board()?.id ? `#${of.number}` : `${boardSlug(of.board_id) ?? "another board"}#${of.number}`;
    const moved = (cleared.repointed?.length ?? 0) > 0;
    notify(`${ctx.slug()}#${written.item.number} is no longer a duplicate of ${ref}.${moved ? ` Dependencies moved to ${ref} were not moved back.` : ""}`);
  });
  const offReloaded = controller.onReloaded((cursor) => {
    const first = !loaded();
    setLoaded(true);
    setError(null);
    setUnavailable(false);
    startStream(cursor);
    // Events between the old stream and this snapshot are not replayed: the
    // item panel re-reads its item.
    if (!first) {
      for (const reload of reloads) reload();
      void props.waiting?.feed.load();
    }
  });
  void controller.load().catch(fail);
  const retryUnavailable = (): void => {
    if (retrying()) return;
    setRetrying(true);
    void controller.reset().catch(fail).finally(() => setRetrying(false));
  };

  // Unmounting (navigation, or a new session's token) ends every request,
  // retry timer and the stream of this view.
  onCleanup(() => {
    offMoved();
    offReloaded();
    controller.dispose();
    disposeToast();
  });

  const statuses = createMemo(() => {
    view.board();
    return store.statuses().slice();
  });
  /**
   * The columns shown: all but the board's Duplicate status while its
   * authoritative total is 0, whatever the filters (phase 16). Hidden, it is
   * no drop target either (pointer targets are the rendered columns, keyboard
   * targets this list). Management and the panel keep the full status set.
   */
  const shownStatuses = createMemo(() =>
    statuses().filter((status) => {
      if (status.role !== "duplicate") return true;
      view.column(status.id);
      return !store.hidesColumn(status.id);
    }),
  );
  const columnIds = mapArray(shownStatuses, (status) => {
    const ids = createMemo((): readonly string[] => {
      view.column(status.id);
      if (!filtering() && !sortedByActivity()) return store.columnIds(status.id);
      for (const id of store.columnIds(status.id)) view.card(id);
      return rawIds(status.id);
    }, undefined, { equals: false });
    const empty = createMemo(() => {
      view.column(status.id);
      return !store.hasMore(status.id) && ids().length === 0;
    });
    return { id: status.id, ids, empty };
  });
  const board = createMemo(() => {
    view.board();
    return unavailable() ? null : store.board();
  });
  const deleted = createMemo(() => {
    view.board();
    return store.boardDeleted;
  });
  const viewKey = createMemo(() => {
    const id = board()?.id;
    return id && !deleted() ? `board.view.${id}` : undefined;
  });
  const [listChoice, setListChoice] = createSignal<boolean>();
  const listKey = createMemo(() => {
    const key = viewKey();
    return key && (listChoice() ?? (readPreference(key).list === true)) ? key : undefined;
  });
  const changeLayout = (list: boolean): void => {
    const key = viewKey();
    if (!key || dragging()) return;
    setListChoice(list);
    writePreference(key, { ...readPreference(key), list });
  };
  const instructionsStale = createMemo(() => {
    view.board();
    return store.instructionsStale();
  });
  const outOfSync = createMemo(() => {
    view.board();
    return store.outOfSync;
  });
  const member = createMemo(() => {
    view.board();
    return store.member;
  });
  /** The membership read failed: the role is unknown until Retry reads it (the join prompt cannot show meanwhile). */
  const membershipFailed = createMemo(() => {
    view.board();
    return store.membershipFailed;
  });
  /** Admin-only controls (the instructions editor) are hidden only from a known non-admin. */
  const admin = createMemo(() => {
    view.board();
    return store.admin;
  });
  const movePolicy = createMemo(() => {
    view.board();
    return store.movePolicy;
  });
  const labelOptions = createMemo((): Label[] => {
    view.labels();
    return unavailable() ? [] : store.labels().filter((label) => label.applies_to !== (kind === "task" ? "project" : "task"));
  });
  const groupName = (label: Label): string | undefined => (label.group ? store.label(label.group)?.name : undefined);
  const projectOptions = createMemo(() => {
    view.projects();
    return unavailable() ? [] : store.projects().slice();
  });

  // Follow a rename: requests already use the board's id; keep the address
  // bar's slug current without re-routing (replaceState fires no hashchange).
  const slugsSeen = new Set([props.slug]);
  createEffect(() => {
    const slug = board()?.slug;
    const item = props.item();
    if (deleted() || slug === undefined) return;
    const open = section();
    // An attachment previewed over the item (`…/a/<att_…>`) stays in the address,
    // and so does the search (`?q=`), so a filtered board is linkable.
    // Only an address naming what this view shows (under any slug this board
    // had while mounted) is respelled: one that is ahead of it (a navigation
    // whose hashchange is still to come, such as Back) is App's to route,
    // never overwritten. `parseRoute` ignores the search.
    slugsSeen.add(slug);
    const shown = parseRoute(location.hash);
    // A project page's tab (`…/activity`, `/tasks`) stays in the address too.
    const path = open !== null ? settingsHash(slug, open) : item === null ? boardHash(slug, kind) : itemHash(slug, kind, item, shown?.tab, shown?.attachment);
    const same = shown !== null && slugsSeen.has(shown.slug) && shown.kind === kind && (shown.settings ?? null) === open && (shown.item ?? null) === item;
    if (same) {
      // A route change (Back, Forward, a link) brings the search its address
      // carries; an address without one (a panel's link to another item) keeps
      // the current search. Read untracked: typing never re-runs this.
      const incoming = untrack(() => (location.hash.includes("?") ? hashQuery(location.hash) : query()));
      if (open === null && incoming !== untrack(query)) setQuery(incoming);
      const hash = open !== null ? path : withQuery(path, incoming);
      if (location.hash !== hash) replaceAddress(history.state, location.search + hash);
    }
    // The address names the board's slug now (a rename, or an old slug that
    // resolved to it): routing to it keeps this view mounted.
    if (slug !== props.slug) props.onSlug?.(slug);
  });

  // A filter naming a deleted label or project falls back to showing everything.
  createEffect(() => {
    const label = labelFilter();
    view.labels();
    if (label !== "" && store.label(label) === undefined) setLabelFilter("");
  });
  createEffect(() => {
    const project = projectFilter();
    view.projects();
    if (project !== "" && project !== "none" && store.projectGone(project)) setProjectFilter("");
  });

  // The inbox, instructions, activity and members panels share a place: opening one closes the others.
  createEffect(() => {
    if (!props.inbox?.open()) return;
    setShowInstructions(false);
    setShowActivity(false);
    setShowMembers(false);
  });
  // Opening an item (a card, a link, an inbox message) closes them all.
  createEffect(() => {
    if (props.item() === null) return;
    props.inbox?.setOpen(false);
    setShowInstructions(false);
    setShowActivity(false);
    setShowMembers(false);
  });
  const changeSettings = (next: Settings): void => {
    setSettings(next);
    // Unavailable storage keeps the choice for this view only.
    // Only this view's key: the Sub-tasks block owns hideDoneSubtasks.
    writeSettings({ dropMessage: next.dropMessage });
  };

  // The pickers' agents: read once, when a detail panel first opens.
  const [agentsWanted, setAgentsWanted] = createSignal(false);
  createEffect(() => {
    if (props.item() !== null) setAgentsWanted(true);
  });
  const [agents] = createResource(agentsWanted, (wanted) => (wanted ? listAgents(props.client.rpc).catch(() => []) : []));
  // The pickers' rows carry presence when read: it seeds ids the cache does not know.
  createEffect(() => {
    const list = agents();
    if (presence && list && list.length > 0) presence.cache.seed(list);
  });

  /** A task of this board, as the opener takes it (a click or Enter: the page; `Space`: the peek). */
  const openable = (number: number): Openable => ({
    key: String(number),
    go: () => {
      setHash(withQuery(itemHash(slug(), kind, number), query()));
    },
  });
  const openerBusy = (): boolean => unavailable() || settingsOpen() || creating() !== null || pendingDrop() !== null || modalOpen();
  const [listOrder, setListOrder] = createSignal<() => Iterable<string>>();
  const opener = itemOpener({
    root: () => root,
    openKey: () => (props.item() === null ? null : String(props.item())),
    card: (id) => {
      const card = store.card(id);
      return card === undefined ? undefined : openable(card.number);
    },
    // Tracked as a column tracks its cards (`Column.tsx`), so the page's previous and next follow
    // live changes: a task moved, removed, or no longer matching the search.
    order: function* () {
      if (listKey()) return yield* listOrder()?.() ?? [];
      for (const status of shownStatuses()) {
        view.column(status.id);
        if (filtering() || sortedByActivity()) for (const id of store.columnIds(status.id)) view.card(id);
        yield* ctx.ids(status.id);
      }
    },
    close: () => closeItem(),
    busy: openerBusy,
  });
  const pageOpen = (): boolean => !unavailable() && opener.pageOpen();
  const openItem = (number: number): void => opener.open(openable(number));
  const layoutAvailable = (): boolean => !!viewKey() && !openerBusy() && props.item() === null && dragging() === null;
  onCleanup(registerShortcut({ id: "board.layout", key: "v", scope: "board", label: "Switch board layout", when: layoutAvailable, run: () => changeLayout(!listKey()) }));
  const layoutKey = shortcutKey("board.layout");
  // `/` goes to the search field; ⌘K / Ctrl+K opens quick open (also from a field).
  onCleanup(registerShortcut({ id: "search.focus", key: "/", scope: "board", label: "Search", when: () => !unavailable() && !pageOpen(), run: () => searchField?.focus() }));
  onCleanup(registerShortcut({ ...QUICK_OPEN, when: () => !openerBusy(), run: () => setPaletteOpen(true) }));
  /** What quick open lists: this board's loaded cards, the daemon's title search, then boards returned by the board list (plus Unified). */
  const paletteProviders = ({ loadedCards, titleSearch, boards }: PaletteKit): PaletteProvider[] => {
    const describe = (card: ItemCard, slug?: string): { detail: string; open: () => void } => {
      const cardSlug = slug ?? boardSlug(card.board_id) ?? card.board_id;
      const status = card.board_id === store.board()?.id ? store.status(card.status_id)?.name : undefined;
      const where = status ?? (card.status_category === undefined ? "" : CATEGORY_NAME[card.status_category as keyof typeof CATEGORY_NAME] ?? "");
      return {
        detail: where === "" ? `${cardSlug}#${card.number}` : `${cardSlug}#${card.number} · ${where}`,
        open: () => {
          if (card.board_id === store.board()?.id) openItem(card.number);
          else setHash(itemHash(cardSlug, kind, card.number));
        },
      };
    };
    const known = function* (): Iterable<KnownCard> {
      for (const status of store.statuses()) {
        for (const id of store.heldIds(status.id)) {
          const card = store.card(id);
          if (card === undefined) continue;
          yield { card, slug: boardSlugNow(), labelName, ...describe(card) };
        }
      }
    };
    const server = titleSearch("daemon", props.client, { kind, preferBoard: () => store.board()?.id, slugOf: (board) => boardSlug(board), describe });
    const boardsProvider = boards("boards", props.client);
    return server === null ? [loadedCards("board", known, kind), boardsProvider] : [loadedCards("board", known, kind), server, boardsProvider];
  };
  /** Opens the create form (from a column's "+", with its status preset). */
  const openCreate = (preset?: StatusId): void => {
    if (settingsOpen() || creating() !== null || pendingDrop() !== null || board() === null || store.boardDeleted) return;
    setAgentsWanted(true);
    setCreating(preset === undefined ? {} : { preset });
  };
  // `c` opens the create form (the shortcut registry keeps it out of fields and dialogs).
  onCleanup(registerShortcut({ id: "item.create", key: "c", scope: "board", label: kind === "task" ? "New task" : "New project", when: () => !pageOpen(), run: () => openCreate() }));
  /** The create form's columns: the board's, but never the Duplicate status. */
  const createStatuses = createMemo(() => statuses().filter((status) => status.role !== "duplicate"));
  /** The description's `@` autocomplete, as the item panel builds it. */
  const createDirectory = props.client.manifest?.features.includes(MENTIONS_FEATURE)
    ? {
        agents,
        rpc: props.client.rpc,
        get boardId() {
          return store.board()?.id ?? props.slug;
        },
        presence: (agent: Agent) => <PresenceDot ui={presence} agent={agent} />,
      }
    : undefined;
  const closeItem = (): void => {
    if (props.item() !== null) setHash(withQuery(boardHash(slug(), kind), query()));
  };
  /**
   * The open task is on another board now (phase 17: moved, or opened by an
   * old number): its current route replaces this one, so Back never returns
   * to the old address (which would only redirect again).
   */
  const followItem = (hash: string): void => relocate(hash);

  // A deleted board has nothing left to follow (the controller disposed
  // itself, closing the stream).
  createEffect(() => {
    if (!deleted()) return;
    stream = null;
    setConn("offline");
  });

  const join = (): void => {
    if (!selfJoinAllowed() || joining()) return;
    setJoining(true);
    controller.join().then(
      () => setJoining(false),
      (e: unknown) => {
        setJoining(false);
        if (isApiError(e) && e.code === "unauthorized") props.onUnauthorized();
        // The app shows its own "not allowed" toast for every 403.
        else if (!(isApiError(e) && e.code === "forbidden")) notify(`Could not join the board: ${e instanceof Error ? e.message : "error"}`);
      },
    );
  };

  const drop = (task: string, status: string, index: number): void => {
    if (unavailable()) return;
    const card = store.card(task);
    const label = card ? `${ctx.slug()}#${card.number}` : kind === "project" ? "Project" : "Task";
    let position: Position;
    if (sortedByActivity()) {
      // The shown order is not the rank order: no rank is computed from it.
      // Reordering within a column is off, and a card dropped on another
      // column goes to the top of that column's rank order.
      if (card !== undefined && card.status_id === status) {
        notify("Sorted by activity: sort by rank to reorder cards within a column.");
        return;
      }
      position = "top";
    } else {
      // `index` counts the shown (filtered) cards: place relative to those.
      const ids = ctx.ids(status).filter((id) => id !== task);
      const after = ids[index - 1];
      const before = ids[index];
      position = before ? { before } : after ? { after } : "top";
    }
    // A change of column may carry a message, when the viewer asked for the prompt.
    if (settings().dropMessage && card !== undefined && card.status_id !== status) {
      setPendingDrop({ task, status, position, label, to: store.status(status)?.name ?? "another column" });
      return;
    }
    move(task, status, position, label);
  };

  const move = (task: string, status: string, position: Position, label: string, message?: string): void => {
    void controller.move(task, status, position, message).then((result) => {
      if (result.ok || store.boardDeleted || controller.isDisposed) return;
      if (result.notMember) {
        setSelfJoinAllowed(allowsBoardSelfJoinAfterRefusal(selfJoinAllowed(), result.error));
        notify(boardMembershipGuidance(`Join this board to move ${label}.`, selfJoinAllowed()));
      }
      else if (errorReason(result.error) === "mark_duplicate_required") notify(`Use “Mark as duplicate of…” in ${label}'s panel to close it as a duplicate.`);
      else if (result.ownerOnly !== undefined) {
        const owner = result.ownerOnly.owner;
        notify(owner !== null ? `Only @${owner.name} or a board admin can move ${label}.` : "Only a board admin can move unowned cards on this board.");
      } else if (result.conflict) notify(`${label} changed meanwhile; it is back where the board has it.`);
      else if (isApiError(result.error) && result.error.code === "unauthorized") props.onUnauthorized();
      // The app shows its own "not allowed" toast for every 403.
      else if (isApiError(result.error) && result.error.code === "forbidden") return;
      else notify(`Could not move ${label}: ${result.error instanceof Error ? result.error.message : "error"}`);
    });
  };

  let root: HTMLElement | undefined;
  let suppressClick = false;
  createEffect(() => {
    if (unavailable() || !root) return;
    const detach = attachDnd({
      root,
      row: ROW,
      ids: (status) => ctx.ids(status),
      statuses: () => shownStatuses().map((s) => s.id),
      // Moves need membership: a known non-member joins first.
      canDrag: (task) => !listKey() && !store.isPending(task) && store.member !== false,
      drop,
      label: (task) => {
        const card = store.card(task);
        return card ? `${ctx.slug()}#${card.number} ${card.title}` : task;
      },
      statusName: (status) => store.status(status)?.name ?? "column",
      announce: setAnnouncement,
      dragging: (task) => {
        setDragging(task);
        // The click that ends a pointer drag must not open the card.
        if (task === null) {
          suppressClick = true;
          setTimeout(() => (suppressClick = false), 0);
        }
      },
    });
    // A click (not a drag) on a card, or Enter on a focused one, opens its detail panel.
    const cardAt = (target: EventTarget | null): number | undefined => {
      if (!(target instanceof Element) || target.closest("a, button, input, textarea, select")) return undefined;
      const id = target.closest<HTMLElement>("[data-task]")?.dataset.task;
      return id === undefined ? undefined : store.card(id)?.number;
    };
    const onClick = (e: MouseEvent): void => {
      if (suppressClick || e.button !== 0) return;
      const number = cardAt(e.target);
      if (number !== undefined) openItem(number);
    };
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== "Enter" || dragging() !== null) return;
      const number = e.target instanceof HTMLElement && e.target.dataset.task !== undefined ? cardAt(e.target) : undefined;
      if (number === undefined) return;
      e.preventDefault();
      openItem(number);
    };
    root.addEventListener("click", onClick);
    root.addEventListener("keydown", onKey);
    onCleanup(() => {
      detach();
      root?.removeEventListener("click", onClick);
      root?.removeEventListener("keydown", onKey);
    });
  });

  const noun = kind === "project" ? "project" : "task";
  const slug = (): string => board()?.slug ?? props.slug;
  const clearFilters = (): void => {
    setQuery("");
    setLabelFilter("");
    setProjectFilter("");
    setPrFilterText("");
    setCategoryFilter("");
    setStaleFilter(0);
  };
  const noMatches = createMemo(() =>
    loaded() && !deleted() && !unavailable() && !settingsOpen() && (filtersActive(filters()) || !!queryFilter()) &&
    columnIds().length > 0 && columnIds().every((c) => c.empty())
  );
  const noMatchesText = (): string => {
    const p: string[] = [];
    const add = (k: string, v?: string, q = true): void => {
      if (!v) return;
      const safe = redactText(v);
      p.push(q ? `${k} “${safe}”` : `${k} ${safe}`);
    };
    if (queryFilter()) add("search", query().trim());
    if (labelFilter()) {
      view.labels();
      add("label", store.label(labelFilter())?.name);
    }
    add("project", projectFilter() === "none" ? "No project" : projectOptions().find((x) => x.id === projectFilter())?.title);
    add("category", CATEGORY_NAME[categoryFilter()], false);
    add("PR", prFilter() ? prFilterText().trim() : undefined, false);
    if (ownerActivity && staleFilter() > 0) add("stale", STALE_OPTIONS.find((o) => o.ms === staleFilter())?.label, false);
    const s = p.join(", ");
    return redactText(s ? `${s[0]!.toUpperCase()}${s.slice(1)} ${p.length === 1 ? "hides" : "hide"} every ${noun}.` : `Current filters hide every ${noun}.`);
  };

  // The header's panel toggles, shared by the inline buttons and the ⋯ menu's rows.
  const toggleInstructions = (): void => {
    const show = !showInstructions();
    if (show) {
      props.inbox?.setOpen(false);
      setShowActivity(false);
      setShowMembers(false);
    }
    setShowInstructions(show);
  };
  const toggleActivity = (): void => {
    const show = !showActivity();
    if (show) {
      props.inbox?.setOpen(false);
      setShowInstructions(false);
      setShowMembers(false);
      closeItem();
    }
    setShowActivity(show);
  };
  const toggleMembers = (): void => {
    const show = !showMembers();
    if (show) {
      props.inbox?.setOpen(false);
      setShowInstructions(false);
      setShowActivity(false);
      closeItem();
    }
    setShowMembers(show);
  };
  /** The ⋯ menu's rows (below 1100 px): the inline actions, then the viewer's setting. */
  const moreItems = (): MenuItem[] => {
    const b = board();
    const rows: MenuItem[] = [];
    if (b) {
      rows.push({ id: "instructions", label: `Instructions v${b.instructions_version}`, testid: "more-instructions" });
      if (activityFeature) rows.push({ id: "activity", label: "Activity", testid: "more-activity" });
      rows.push({ id: "members", label: "Members", testid: "more-members" });
      rows.push({ id: "board-settings", label: "Board settings", testid: "more-board-settings" });
    }
    rows.push({ id: "drop-message", label: "Ask for a message when I move a card", kind: "checkbox", checked: settings().dropMessage, group: "viewer", title: "Ask for a message when I move a card to another column", testid: "more-drop-message" });
    return rows;
  };
  const moreSelect = (item: MenuItem): void | "keep" => {
    if (item.id === "instructions") toggleInstructions();
    else if (item.id === "activity") toggleActivity();
    else if (item.id === "members") toggleMembers();
    else if (item.id === "board-settings") setHash(settingsHash(slug()));
    else if (item.id === "drop-message") {
      changeSettings({ ...settings(), dropMessage: !settings().dropMessage });
      return "keep";
    }
  };

  return (
    <div class="app">
      <Topbar
        client={props.client}
        identity={props.identity}
        title={redactText(board()?.name ?? props.slug)}
        titleTooltip={redactText(board()?.name ?? props.slug)}
        afterTitle={
          <Show when={board()}>
            {(b) => (
              <span class="board-slug" title={b().slug}>
                {b().slug}
              </span>
            )}
          </Show>
        }
        actions={
          <>
            {/* The board's actions: inline when there is room, else behind ⋯ (shell.css). */}
            <div class="topbar-actions">
              <Show when={board()}>
                {(b) => (
                  <button
                    type="button"
                    class="tool"
                    data-testid="instructions-toggle"
                    aria-expanded={showInstructions()}
                    aria-controls="instructions-panel"
                    onClick={toggleInstructions}
                  >
                    Instructions <span class="version">v{b().instructions_version}</span>
                  </button>
                )}
              </Show>
              <Show when={activityFeature && board()}>
                <button type="button" class="tool" data-testid="activity-toggle" aria-expanded={showActivity()} aria-controls="activity-panel" onClick={toggleActivity}>
                  Activity
                </button>
              </Show>
              <Show when={board()}>
                <button type="button" class="tool" data-testid="members-toggle" aria-expanded={showMembers()} aria-controls="members-panel" onClick={toggleMembers}>
                  Members
                </button>
              </Show>
              <Show when={board()}>
                <Tooltip label="Board settings">
                  <a
                    class="tool gear"
                    href={settingsHash(slug())}
                    data-testid="board-settings-open"
                    aria-label="Board settings"
                    aria-current={settingsOpen() ? "page" : undefined}
                  >
                    <GearIcon />
                  </a>
                </Tooltip>
              </Show>
              <SettingsMenu settings={settings} change={changeSettings} />
            </div>
            <TopbarMore items={moreItems} onSelect={moreSelect} />
            <Show when={prFeature}>
              <FindPr rpc={props.client.rpc} onUnauthorized={props.onUnauthorized} />
            </Show>
          </>
        }
        waiting={props.waiting}
        inbox={props.inbox}
        connection={unavailable() ? undefined : outOfSync() ? "offline" : conn()}
      />
      <div class="toolbar" hidden={settingsOpen() || unavailable()} inert={pageOpen() || unavailable()}>
        <Show when={board() && !deleted()}>
          <Button
            variant="primary"
            size="sm"
            class="new-item"
            testid="new-item"
            shortcut="item.create"
            onClick={() => openCreate()}
          >
            {`New ${noun}`}
          </Button>
        </Show>
        <nav class="kind-toggle" aria-label="Item kind" data-testid="kind-toggle">
          <a href={boardHash(slug(), "task")} aria-current={kind === "task" ? "page" : undefined} data-kind="task">
            Tasks
          </a>
          <a href={boardHash(slug(), "project")} aria-current={kind === "project" ? "page" : undefined} data-kind="project">
            Projects
          </a>
        </nav>
        <div class="view-toggle" hidden={!viewKey()} role="group" aria-label="Board layout" data-testid="view-toggle">
          {[false, true].map((next) => {
            const pressed = () => next === !!listKey();
            return (
              <button type="button" class="ui-button" data-size="sm" data-variant={pressed() ? "secondary" : "ghost"}
                disabled={!!dragging()} aria-disabled={!!dragging()}
                aria-pressed={pressed()} aria-keyshortcuts={pressed() ? undefined : layoutKey} onClick={() => changeLayout(next)}>
                {next ? "List" : "Board"}
                <Show when={!pressed()}><kbd class="ui-button-shortcut" aria-hidden="true">{keyLabel(layoutKey)}</kbd></Show>
              </button>
            );
          })}
        </div>
        <div class="board-search">
          <SearchField
            label={`Search ${noun}s`}
            placeholder={`Search ${noun}s`}
            shortcut="/"
            value={query()}
            onInput={setQuery}
            onEnter={() => setPaletteOpen(true)}
            testid="board-search"
            ref={(el) => (searchField = el)}
          />
        </div>
        {searchNotice()}
        <label class="filter">
          <span>Label</span>
          <select data-testid="label-filter" ref={(el) => createEffect(() => { labelOptions(); el.value = labelFilter(); })} onChange={(e) => setLabelFilter(e.currentTarget.value)}>
            <option value="">All labels</option>
            <For each={labelOptions()}>
              {(label) => (
                <option value={label.id}>{redactText(groupName(label) ? `${groupName(label)} › ${label.name}` : label.name)}</option>
              )}
            </For>
          </select>
        </label>
        <Show when={kind === "task"}>
          <label class="filter">
            <span>Project</span>
            <select data-testid="project-filter" ref={(el) => createEffect(() => { projectOptions(); el.value = projectFilter(); })} onChange={(e) => setProjectFilter(e.currentTarget.value)}>
              <option value="">All projects</option>
              <option value="none">No project</option>
              <For each={projectOptions()}>
                {(project) => <option value={project.id}>{redactText(`#${project.number} ${project.title}`)}</option>}
              </For>
            </select>
          </label>
        </Show>
        <label class="filter">
          <span>Category</span>
          <select
            data-testid="category-filter"
            value={categoryFilter()}
            onChange={(e) => setCategoryFilter(e.currentTarget.value as StatusCategory | "")}
          >
            <option value="">All categories</option>
            <For each={STATUS_CATEGORIES}>{(category) => <option value={category}>{CATEGORY_NAME[category]}</option>}</For>
          </select>
        </label>
        <Show when={kind === "task" && prFeature}>
          <label class="filter">
            <span>PR</span>
            <input
              type="text"
              class="pr-filter"
              data-testid="pr-filter"
              placeholder="owner/repo#123 or owner/repo"
              maxLength={2048}
              spellcheck={false}
              aria-invalid={prFilterInvalid()}
              title={prFilterInvalid() ? "Not a pull request (owner/repo#123 or its GitHub URL) or a repository (owner/repo)" : undefined}
              value={prFilterText()}
              onInput={(e) => setPrFilterText(e.currentTarget.value)}
            />
          </label>
        </Show>
        <Show when={ownerActivity}>
          <label class="filter">
            <span>Stale</span>
            <select
              data-testid="stale-filter"
              title="Only owned cards whose owner has not been active for this long"
              value={String(staleFilter())}
              onChange={(e) => setStaleFilter(Number(e.currentTarget.value) || 0)}
            >
              <For each={STALE_OPTIONS}>{(option) => <option value={String(option.ms)}>{option.label}</option>}</For>
            </select>
          </label>
          <label class="filter">
            <span>Sort</span>
            <select
              data-testid="sort-mode"
              title="Activity: stalest owner first within each column, unowned last (reordering within a column is off)"
              value={sortMode()}
              onChange={(e) => setSortMode(e.currentTarget.value === "activity" ? "activity" : "rank")}
            >
              <option value="rank">Rank</option>
              <option value="activity">Activity</option>
            </select>
          </label>
        </Show>
        <Show when={filtering() || prFilterText() !== "" || query() !== ""}>
          <button
            type="button"
            class="tool"
            data-testid="clear-filters"
            onClick={clearFilters}
          >
            Clear filters
          </button>
        </Show>
      </div>
      <Show when={unavailable() || error()}>
        <div class="board-notice">
          <Notice
            intent="danger"
            testid={unavailable() ? "board-unavailable" : "board-error"}
            actions={unavailable() ? <Button variant="link" size="sm" testid="board-retry" busy={retrying()} onClick={retryUnavailable}>Retry</Button> : undefined}
          >
            {unavailable() ? `This board is unavailable. ${boardMembershipGuidance("", false)}` : redactText(error() ?? "")}{" "}
            <a href="#/">All boards</a>
          </Notice>
        </div>
      </Show>
      <Show when={outOfSync() && !deleted() && !unavailable()}>
        <div class="board-notice">
          <Notice
            intent={loaded() ? "info" : "danger"}
            testid="out-of-sync"
            actions={!loaded() ? <Button variant="link" size="sm" testid="board-retry" onClick={() => void controller.load().catch(fail)}>Retry</Button> : undefined}
          >
            {loaded() ? "Lost contact; retrying. The board may be out of date." : "Could not load this board; retrying."}
          </Notice>
        </div>
      </Show>
      <Show when={deleted()}>
        <div class="notice error" role="alert" data-testid="board-deleted">
          This board was deleted. <a href="#/">All boards</a>
        </div>
      </Show>
      <Show when={membershipFailed() && !deleted() && !unavailable() && !settingsOpen()}>
        <div class="notice error" role="status" data-testid="membership-error" inert={pageOpen()}>
          Couldn't check your membership of this board.{" "}
          <button type="button" class="tool" data-testid="membership-retry" onClick={() => controller.retryMembership()}>
            Retry
          </button>
        </div>
      </Show>
      <Show when={member() === false && !deleted() && board()}>
        {(b) => (
          <section class="notice join" data-testid="join-prompt" aria-labelledby="join-title" inert={pageOpen()}>
            <div class="join-head">
              <h2 id="join-title">You have not joined this board</h2>
              <span class="spacer" />
              <Show when={selfJoinAllowed()}>
                <button type="button" class="primary" data-testid="join-board" disabled={joining()} onClick={join}>
                  {joining() ? "Joining…" : "Join board"}
                </button>
              </Show>
            </div>
            <p class="muted">
              Agents on this board follow its instructions (version {b().instructions_version}).{" "}
              {boardMembershipGuidance("Join it to move cards.", selfJoinAllowed())}
            </p>
            <div class="join-instructions">
              <InstructionsText text={b().instructions} />
            </div>
          </section>
        )}
      </Show>
      <Show when={noMatches()}>
        <div class="board-empty" role="status" data-testid="no-matches" inert={pageOpen()}>
          <span class="board-empty-text"><strong>No matches.</strong> {noMatchesText()}</span>
          <Button variant="link" size="sm" testid="no-matches-clear" onClick={clearFilters}>
            Clear filters
          </Button>
        </div>
      </Show>
      <main
        class="board"
        ref={root}
        aria-busy={!loaded()}
        data-loaded={loaded() ? "true" : "false"}
        data-kind={kind}
        data-member={member() === null ? "unknown" : member() ? "true" : "false"}
        data-admin={admin() === null ? "unknown" : admin() ? "true" : "false"}
        data-move-policy={movePolicy()}
        hidden={settingsOpen() || unavailable()}
        inert={pageOpen()}
      >
        <Show when={!deleted() && !unavailable()}>
          <Show when={listKey()} fallback={<For each={shownStatuses()}>{(status) => <Column status={status} ctx={ctx} />}</For>} keyed>
            {(key) => <ListView ctx={ctx} viewKey={key} statuses={shownStatuses} onOrder={(order) => setListOrder(() => order)} open={openItem} item={props.item} keyboard={layoutAvailable} />}
          </Show>
        </Show>
      </main>
      <Show when={settingsOpen() && loaded() && !deleted()}>
        <BoardSettings
          section={() => section() ?? ""}
          hidden={unavailable()}
          client={props.client}
          controller={controller}
          view={view}
          presence={presence}
          member={member}
          admin={admin}
          tap={(fn) => {
            taps.add(fn);
            return () => taps.delete(fn);
          }}
          onReload={(fn) => {
            reloads.add(fn);
            return () => reloads.delete(fn);
          }}
          notify={notify}
          onUnauthorized={props.onUnauthorized}
        />
      </Show>
      <Show when={showInstructions() && board()}>
        {(b) => (
          <aside class="panel" id="instructions-panel" data-testid="instructions-panel" aria-labelledby="instructions-title">
            <header class="panel-head">
              <h2 id="instructions-title">Instructions</h2>
              <span class="version" data-testid="instructions-version">
                Version {b().instructions_version}
              </span>
              <Show when={instructionsStale()}>
                <span class="muted" data-testid="instructions-stale">updating…</span>
              </Show>
              <Show when={admin()}>
                <span class="role-chip" data-testid="viewer-role" title="You are an admin of this board">
                  admin
                </span>
              </Show>
              <span class="spacer" />
              <Show when={member() !== false && admin() !== false}>
                {/* The editor lives on the settings page; whoever could edit here edits there. */}
                <a class="tool" data-testid="instructions-edit" href={settingsHash(slug(), "instructions")} onClick={() => setShowInstructions(false)}>
                  Edit
                </a>
              </Show>
              <button type="button" class="tool" aria-label="Close instructions" onClick={() => setShowInstructions(false)}>
                Close
              </button>
            </header>
            <div class="panel-body">
              <InstructionsText text={b().instructions} />
            </div>
          </aside>
        )}
      </Show>
      <Show when={showActivity() && loaded() && !deleted() && board()}>
        {(b) => (
          <BoardActivityPanel
            rpc={props.client.rpc}
            boardId={b().id}
            slug={slug}
            kind={kind}
            status={(id) => store.status(id)}
            tap={(fn) => {
              taps.add(fn);
              return () => taps.delete(fn);
            }}
            onReload={(fn) => {
              reloads.add(fn);
              return () => reloads.delete(fn);
            }}
            close={() => setShowActivity(false)}
            onUnauthorized={props.onUnauthorized}
            boardSlug={boardSlug}
            features={props.client.manifest?.features}
            attachments={attachmentTransport !== undefined}
          />
        )}
      </Show>
      <Show when={showMembers() && loaded() && !deleted() && board()}>
        {(b) => (
          <MembersPanel
            rpc={props.client.rpc}
            boardId={b().id}
            presence={presence}
            tap={(fn) => {
              taps.add(fn);
              return () => taps.delete(fn);
            }}
            onReload={(fn) => {
              reloads.add(fn);
              return () => reloads.delete(fn);
            }}
            close={() => setShowMembers(false)}
            onUnauthorized={props.onUnauthorized}
          />
        )}
      </Show>
      <Show when={loaded() && !deleted() && props.item() !== null ? `${props.item()} ${panelMount()}` : null} keyed>
        {(key) => (
          <ItemPanel
            number={Number(key.split(" ")[0])}
            mount={Number(key.split(" ")[1])}
            boardId={store.board()?.id ?? props.slug}
            hidden={unavailable()}
            slug={slug}
            kind={kind}
            rpc={props.client.rpc}
            self={props.client.agent?.id ?? null}
            member={member}
            membershipMark={() => store.membershipMark}
            refusedNotMember={(mark) => controller.refusedNotMember(mark)}
            admin={admin}
            refusedNotAdmin={(mark) => controller.refusedNotAdmin(mark)}
            pullRequests={prFeature}
            dependencies={hasDependencies(props.client.manifest)}
            crossBoardDependencies={props.client.manifest?.features.includes(CROSS_BOARD_DEPENDENCIES_FEATURE) ?? false}
            estimateScale={() => board()?.estimate_scale}
            due={props.client.manifest?.features.includes(ITEM_DUE_FEATURE) ?? false}
            fields={props.client.manifest?.features.includes(ITEM_FIELDS_FEATURE) ?? false}
            subscriptionLevels={hasSubscriptionLevels(props.client.manifest)}
            waiting={waitingEntry(props.identity, props.client.manifest?.features ?? null) !== "hidden"}
            account={props.identity}
            ownerGuard={props.client.manifest?.features.includes(OWNER_GUARD_FEATURE) ?? false}
            mentions={props.client.manifest?.features.includes(MENTIONS_FEATURE) ?? false}
            relations={relationsFeature}
            boardSlug={boardSlug}
            features={props.client.manifest?.features}
            attachmentQuota={props.client.manifest?.limits?.attachment_board_quota_bytes}
            relocate={(to, number, toSlug) => followItem(itemHash(toSlug ?? boardSlug(to) ?? to, "task", number))}
            onMoved={(fn) => controller.onMoved(fn)}
            attachments={attachmentTransport}
            join={join}
            joining={joining}
            label={(id) => store.label(id)}
            labelsTick={() => view.labels()}
            labelCatalog={() => store.labels()}
            agents={agents}
            presence={presence}
            tap={(fn) => {
              taps.add(fn);
              return () => taps.delete(fn);
            }}
            onReload={(fn) => {
              reloads.add(fn);
              return () => reloads.delete(fn);
            }}
            streamState={conn}
            close={closeItem}
            layout={opener.layout()}
            walk={opener.walk}
            shown={opener.shown}
            expand={() => opener.open(openable(Number(key.split(" ")[0])))}
            deleted={(ref) => {
              notify(`${ref} was deleted.`);
              closeItem();
            }}
            remount={() => setPanelMount((n) => n + 1)}
            onUnauthorized={props.onUnauthorized}
          />
        )}
      </Show>
      <Show when={creating()}>
        {(open) => (
          <CreateItemForm
            hidden={unavailable()}
            kind={kind}
            statuses={createStatuses()}
            preset={open().preset}
            labels={labelOptions()}
            groupName={groupName}
            projects={kind === "task" ? projectOptions() : []}
            agents={agents}
            directory={createDirectory}
            create={(draft, key) => controller.createItem(draft, key)}
            selfJoinAllowed={selfJoinAllowed()}
            join={() =>
              controller.join().then(
                () => true,
                (e: unknown) => {
                  if (isApiError(e) && e.code === "unauthorized") props.onUnauthorized();
                  else if (!(isApiError(e) && e.code === "forbidden")) notify(`Could not join the board: ${e instanceof Error ? e.message : "error"}`);
                  return false;
                },
              )
            }
            onCreated={(item) => {
              setCreating(null);
              openItem(item.number);
            }}
            onCancel={() => setCreating(null)}
            onUnauthorized={props.onUnauthorized}
          />
        )}
      </Show>
      <Show when={pendingDrop()}>
        {(drop) => (
          <DropMessage
            hidden={unavailable()}
            drop={drop()}
            cancel={() => setPendingDrop(null)}
            confirm={(message) => {
              const d = drop();
              setPendingDrop(null);
              move(d.task, d.status, d.position, d.label, message);
            }}
          />
        )}
      </Show>
      <Show when={!unavailable() && paletteOpen()}>
        <Palette providers={paletteProviders} placeholder={kind === "project" ? "Find a project or board" : "Find a task or board"} onClose={() => setPaletteOpen(false)} />
      </Show>
      {picker.menu()}
      {toast()}
      <div class="sr-only" aria-live="assertive">
        {redactText(announcement())}
      </div>
    </div>
  );
}
