// Menu: the one list core every menu and picker shares (docs/design/
// overlays.md, interaction.md; the pickers build on it). A
// `MenuList` renders rows of actions, checkbox or radio choices, with a
// leading icon, the label (its filter match highlighted), a trailing count
// and the shortcut hint ("menus teach shortcuts"), or a chevron to a nested
// submenu. Groups split by a divider. It takes its rows from an array or an
// async source (loading, empty and error states), filters them as the user
// types, offers "Create 'x'", caps long lists with a footer, and owns the
// keyboard:
//
// - `menu` mode (a Menu): roving focus over `menuitem` /
//   `menuitemcheckbox` / `menuitemradio` rows. Up, Down, Home, End move;
//   Enter or Space picks; → opens a submenu, ← or Esc closes it; typing
//   filters (type-to-filter), Backspace edits the filter, Esc clears it
//   first; Tab closes the menu. A checkbox menu stays open while picking.
// - `listbox` mode (a Combobox, Select-like pickers with a field): focus
//   stays in the caller's field, which drives the list through
//   `MenuListApi` (`aria-activedescendant`); rows are `option`s.
//
// When the row that has focus disappears (a live update), focus moves to the
// row now in its place, so the open menu keeps the keyboard; only a list that
// has left the document hands focus back to the trigger (`returnFocus`).
// Agent-written labels are text only.
import { createEffect, createMemo, createSignal, For, on, onCleanup, onMount, Show, type JSX } from "solid-js";
import { ChevronDownIcon } from "./icons";
import { CheckIcon, ChevronRightIcon, PlusIcon } from "./panelIcons";
import { SearchField } from "./SearchField";
import { uid } from "./ids";
import { isComposing } from "./layers";
import type { Placement, Rect } from "./place";
import { Popover, type CloseReason } from "./Popover";
import { redactText } from "../safeLinks";

import { highlight, matchesQuery, type Filterable } from "./menuFilter";
import { keyLabel, shortcutKey } from "./shortcuts";
import "./button.css";
import "./menu.css";

export interface MenuItem extends Filterable {
  /** Unique within the list. */
  id: string;
  /** `action` (default), or a choice: `checkbox` (several) or `radio` (one). */
  kind?: "action" | "checkbox" | "radio";
  checked?: boolean;
  disabled?: boolean;
  /** A destructive action: its own last group, destructive ink. */
  destructive?: boolean;
  /** Rows of one group are kept together; a new group starts after a divider. */
  group?: string;
  /** Optional heading shown above the first row of this group. */
  groupLabel?: string;
  /** A leading glyph: a StatusGlyph, a PriorityIcon, a presence dot, an avatar. */
  icon?: () => JSX.Element;
  /** A trailing count (`Backlog · 49`) or result detail. */
  count?: JSX.Element;
  /** A shortcut id or key, shown at the end. */
  shortcut?: string;
  /** Nested rows: opens beside this row (a property's values). */
  submenu?: MenuSource;
  /** The full text, shown on hover when the label is cut off. */
  title?: string;
  /**
   * The label's matched spans (`[start, end)`), from a caller's own matcher (the
   * omni-search's fuzzy one): they replace the filter's substring highlight.
   */
  spans?: ReadonlyArray<readonly [number, number]>;
  /** Data attributes for the row (`{ board: "web" }` → `data-board="web"`). */
  data?: Record<string, string>;
  testid?: string;
}

/** Rows, or a source asked with the current filter text (loading, empty and error states). */
export type MenuSource = readonly MenuItem[] | ((query: string) => Promise<readonly MenuItem[]>);

export interface MenuCreate {
  /** The row's text for a query (default `Create “x”`). */
  label?: (query: string) => string;
  run: (query: string) => void;
}

/** What a caller's field uses to drive a `listbox`-mode list. */
export interface MenuListApi {
  move: (delta: number) => void;
  first: () => void;
  last: () => void;
  /** Picks the current row; false when there is none. */
  pick: () => boolean;
  /** The current row's element id, for `aria-activedescendant`. */
  activeId: () => string | undefined;
  /** The list's element id, for `aria-controls`. */
  listId: string;
}

export interface MenuListProps {
  items: MenuSource;
  /** The list's accessible name (Boards to show). */
  label: string;
  mode?: "menu" | "listbox";
  /** `type` (menu mode): typing filters. `none`: no filter. In listbox mode the caller passes `query`. */
  filter?: "type" | "none";
  /** An editable filter in the menu, including on touch devices. */
  searchLabel?: string;
  pinSearch?: boolean;
  pinSearchReady?: boolean;
  /** The filter text from the caller's field (listbox mode). */
  query?: () => string;
  /** Several choices (listbox mode: `aria-multiselectable`). */
  multiple?: boolean;
  /** A row was picked. Return `keep` to stay open (checkbox rows always stay). */
  onSelect: (item: MenuItem) => void | "keep";
  onClose: (reason: CloseReason) => void;
  waiting?: boolean;
  stayOpen?: boolean;
  notice?: string;
  create?: MenuCreate;
  /** Shown after the rows; gets what was shown and the total. */
  footer?: (info: { shown: number; total: number; query: string }) => JSX.Element;
  /** At most this many rows are rendered (default 200); the footer says so. */
  maxItems?: number;
  emptyText?: string;
  /**
   * Where focus starts (menu mode): the first or last row (opened from the keyboard), the
   * checked row (a Select opens on its value; the first row when none is checked), or the
   * list itself (opened by a click); `none` leaves focus where it is (a submenu opened by hover).
   */
  autoFocus?: "first" | "last" | "checked" | "list" | "none";
  /** Focus goes here when the focused row disappears (the trigger). */
  returnFocus?: () => HTMLElement | undefined;
  /** This list's popover layer, for its submenus. */
  layer?: string;
  /** A submenu's list: ← closes it back to its row. */
  nested?: boolean;
  /** Gets the API: a listbox field drives the list with it, and a menu button moves focus into its open list. */
  api?: (api: MenuListApi) => void;
  testid?: string;
}

const CREATE_ID = "\u0000create";
const RETRY_ID = "\u0000retry";
/** Destructive rows' own group: last, after a divider. */
const DESTRUCTIVE_GROUP = "\u0000destructive";


const rowRole = (item: MenuItem, mode: "menu" | "listbox"): "option" | "menuitem" | "menuitemcheckbox" | "menuitemradio" =>
  mode === "listbox" ? "option" : item.kind === "checkbox" ? "menuitemcheckbox" : item.kind === "radio" ? "menuitemradio" : "menuitem";

export function MenuList(props: MenuListProps): JSX.Element {
  const listId = uid("menu");
  const mode = (): "menu" | "listbox" => props.mode ?? "menu";
  const [typed, writeTyped] = createSignal("");
  const [filtered, setFiltered] = createSignal(false);
  let search: HTMLInputElement | undefined;
  const normalize = (value: string): string => {
    const next = redactText(value);
    if (props.create) setFiltered((was) => next !== value || (was && next.includes("…")));
    return next;
  };
  const holdSearchSize = (value: string): void => {
    if (!props.pinSearch) return;
    const layer = listEl?.closest<HTMLElement>(".ui-popover");
    if (!layer || (value && (props.pinSearchReady === false || layer.style.height || shown().length === 0))) return;
    const { width, height } = layer.getBoundingClientRect();
    layer.style.width = value ? `${width}px` : "";
    layer.style.height = value ? `${height}px` : "";
  };
  const setTyped = (value: string): void => {
    const next = normalize(value);
    holdSearchSize(next);
    if (search && search.value !== next) search.value = next;
    writeTyped(next);
  };
  const searching = (): boolean => search !== undefined && document.activeElement === search;
  const query = (): string => (mode() === "listbox" ? (props.query?.() ?? "") : typed());

  /** An end asked for before an async source's rows arrived: it takes the current row when they do. */
  let pendingEnd: "first" | "last" | "checked" | null = null;
  /**
   * Enter or Space pressed on stale rows: the text it was pressed on. The pick waits for the
   * answer to exactly that text, so rows answering other text never take it, whatever order
   * the effects run in (an edit back to the text the rows already answer included).
   */
  let pendingPick: string | null = null;

  // ---- The rows: static, or asked from an async source ---------------------------
  // An async source's rows remember the query they answer (`answeredFor`). From the moment
  // the query changes until the answer for it arrives, the rows on screen are stale: the
  // list is loading, a late answer to an older query is dropped, and the keyboard never
  // picks a stale row (Enter waits for the answer, below). A source starts loading, so an
  // open never announces "No matches" before its first answer.
  const [asked, setAsked] = createSignal<{ state: "loading" | "ready" | "error"; items: readonly MenuItem[]; answeredFor: string | null }>({
    state: typeof props.items === "function" ? "loading" : "ready",
    items: [],
    answeredFor: null,
  });
  let asking = 0;
  /** A new ask: older answers no longer count, and the list loads. */
  const begin = (): number => {
    asking += 1;
    setAsked((prev) => (prev.state === "loading" ? prev : { ...prev, state: "loading" }));
    return asking;
  };
  const fetchRows = (q: string, mine: number): void => {
    const source = props.items;
    if (typeof source !== "function" || mine !== asking) return;
    source(redactText(q)).then(
      (items) => mine === asking && setAsked({ state: "ready", items, answeredFor: q }),
      () => mine === asking && setAsked((prev) => ({ ...prev, state: "error" })),
    );
  };
  const ask = (q: string): void => {
    if (typeof props.items === "function") fetchRows(q, begin());
  };
  let askedOnce = false;
  createEffect(
    on(query, (q) => {
      if (typeof props.items !== "function") return;
      pendingEnd = null;
      // A pick waits for the answer to the text it was pressed on: new text (more typing, Esc
      // clearing the filter) drops it.
      pendingPick = null;
      // Stale from now on (not only when the pause ends); asked once at once, then after a
      // short pause while the user types.
      const mine = begin();
      const timer = setTimeout(() => fetchRows(q, mine), askedOnce ? 150 : 0);
      askedOnce = true;
      onCleanup(() => clearTimeout(timer));
    }),
  );
  /** Whether the rows on screen answer an older query than the one typed (an async source). */
  const stale = (): boolean => typeof props.items === "function" && asked().answeredFor !== query();
  const all = (): readonly MenuItem[] => (typeof props.items === "function" ? asked().items : props.items);
  const matched = createMemo((): readonly MenuItem[] => {
    const q = query();
    // An async source filters on the daemon's side; a static list here.
    return typeof props.items === "function" ? all() : all().filter((item) => matchesQuery(item, q));
  });
  const cap = (): number => props.maxItems ?? 200;
  const shown = createMemo(() => matched().slice(0, cap()));
  createEffect(() => { if (typed()) holdSearchSize(typed()); });
  const createRow = createMemo((): MenuItem | null => {
    const q = query().trim();
    if (props.create === undefined || q === "" || filtered() || redactText(q) !== q || all().some((item) => item.label.toLowerCase() === q.toLowerCase())) return null;
    return { id: CREATE_ID, label: props.create.label ? props.create.label(q) : redactText(`Create “${q}”`), icon: () => <PlusIcon /> };
  });
  const state = (): "loading" | "ready" | "error" => (typeof props.items === "function" ? asked().state : "ready");
  /**
   * Every row the keyboard can reach, in order: the rows, "Create", then destructive rows in
   * their own last group (after a divider, wherever the caller listed them); after a failed
   * ask, Retry is the last.
   */
  const rows = createMemo((): MenuItem[] => {
    const c = createRow();
    const list = shown().filter((item) => item.destructive !== true);
    if (c !== null) list.push(c);
    for (const item of shown()) if (item.destructive === true) list.push({ ...item, group: DESTRUCTIVE_GROUP });
    if (state() === "error") list.push({ id: RETRY_ID, label: "Retry", group: "\u0000retry", testid: "menu-retry" });
    return list;
  });
  const enabled = (): MenuItem[] => rows().filter((item) => item.disabled !== true);

  // ---- The current row ------------------------------------------------------------
  const [active, setActive] = createSignal<string | null>(null);
  /** Whether the current row is painted (a menu opened by click paints it at the first arrow). */
  const [painted, setPainted] = createSignal(props.autoFocus === "first" || props.autoFocus === "last" || props.autoFocus === "checked" || mode() === "listbox");
  const rowEls = new Map<string, HTMLElement>();
  const rowDomId = (id: string): string => `${listId}-${encodeURIComponent(id)}`;
  let listEl: HTMLDivElement | undefined;

  const setCurrent = (id: string | null, focus: boolean): void => {
    setActive(id);
    if (id === null) return;
    const el = rowEls.get(id);
    if (mode() === "menu" && focus) el?.focus();
    el?.scrollIntoView({ block: "nearest" });
  };
  const moveBy = (delta: number): void => {
    const list = enabled();
    if (list.length === 0) return;
    pendingEnd = null;
    // Opened by click: the first arrow paints the current row, without moving.
    if (!painted()) {
      setPainted(true);
      const here = list.find((item) => item.id === active()) ?? list[0];
      if (here !== undefined) setCurrent(here.id, true);
      return;
    }
    const at = list.findIndex((item) => item.id === active());
    const next = at < 0 ? (delta > 0 ? 0 : list.length - 1) : (at + delta + list.length) % list.length;
    setCurrent((list[next] as MenuItem).id, true);
  };
  const toEnd = (last: boolean): void => {
    const list = enabled();
    const item = last ? list[list.length - 1] : list[0];
    setPainted(true);
    pendingEnd = item === undefined ? (last ? "last" : "first") : null;
    if (item !== undefined) setCurrent(item.id, true);
    // No row yet (an async source still loading): the list holds focus, and the asked-for
    // end takes it when the rows arrive (below), so the keys never fall back to a parent menu.
    else if (mode() === "menu") listEl?.focus();
  };

  // When rows change while open. After the user's own filter change, the current row keeps
  // focus if it is still listed, else the first match takes it. After a live update (the
  // filter unchanged, or a pick that removed its own row), a gone current row hands over to
  // the row now in its place (else the last), and if it had focus, focus moves there (the
  // list itself when no row is left), so the open menu keeps the keyboard. Only a list that
  // is no longer in the document hands focus back to the trigger.
  // An async source's new answer moves the current row to its first match (never the row
  // in an old one's place, never "Create" kept from the stale rows): it answers new text.
  let lastQuery = query();
  let lastAnswer: string | null = null;
  let prevIds: string[] = [];
  const settle = (list: MenuItem[]): void => {
    const prev = prevIds;
    prevIds = list.map((item) => item.id);
    const id = active();
    const kept = id !== null && list.some((item) => item.id === id);
    const answer = typeof props.items === "function" ? asked().answeredFor : null;
    const answered = answer !== lastAnswer;
    lastAnswer = answer;
    const filtered = query() !== lastQuery;
    lastQuery = query();
    // Opened from the keyboard (Down or Up) before an async source answered: the end it
    // asked for takes the current row now that rows are here, not always the first.
    const waiting = pendingEnd;
    if (id === null && waiting !== null) {
      const live = enabled();
      const end = waiting === "checked"
        ? (live.find((item) => item.checked === true) ?? live[0])
        : waiting === "last" ? live[live.length - 1] : live[0];
      if (end !== undefined) {
        pendingEnd = null;
        setActive(end.id);
        queueMicrotask(() => {
          const at = document.activeElement;
          if (active() === end.id && (at === listEl || at === null || at === document.body)) {
            setCurrent(end.id, true);
          }
        });
        return;
      }
    }
    // A new answer: its first match is current. A menu opened by a click with no row current
    // yet keeps focus on its list (the initial list, below).
    if (answered && (mode() !== "menu" || id !== null)) {
      const first = enabled()[0]?.id ?? null;
      if (mode() !== "menu" || searching()) {
        setActive(first);
        return;
      }
      queueMicrotask(() => {
        if (first !== null) setCurrent(first, true);
        else listEl?.focus();
      });
      return;
    }
    if (filtered) {
      if (mode() !== "menu" || searching()) {
        if (!kept) setActive(enabled()[0]?.id ?? null);
        return;
      }
      const next = kept ? id : (enabled()[0]?.id ?? null);
      if (next !== null) setCurrent(next, true);
      else listEl?.focus();
      queueMicrotask(() => {
        if (next !== null) setCurrent(next, true);
        else listEl?.focus();
      });
      return;
    }
    const lost = mode() === "menu" && (document.activeElement === null || document.activeElement === document.body);
    if (kept) {
      if (lost && !searching() && listEl?.isConnected === true) {
        const restore = (): void => {
          if (active() === id && (document.activeElement === null || document.activeElement === document.body)) setCurrent(id, true);
        };
        restore();
        queueMicrotask(restore);
      }
      return;
    }
    // The list itself holds focus, waiting for rows (opened from the keyboard on an async
    // source): the first row takes it now.
    if (mode() === "menu" && id === null && painted() && listEl !== undefined && document.activeElement === listEl) {
      const first = enabled()[0];
      if (first !== undefined) queueMicrotask(() => setCurrent(first.id, true));
      return;
    }
    const before = id === null ? -1 : prev.indexOf(id);
    const live = enabled();
    // The first enabled row at or after the gone row's place, else the last one.
    const heir = before < 0 ? live[0] : (live.find((item) => list.indexOf(item) >= before) ?? live[live.length - 1]);
    if (!lost || id === null) {
      setActive(heir?.id ?? null);
      return;
    }
    if (listEl?.isConnected !== true) {
      setActive(heir?.id ?? null);
      props.returnFocus?.()?.focus();
      return;
    }
    if (heir !== undefined) setCurrent(heir.id, true);
    else {
      setActive(null);
      listEl?.focus();
    }
    queueMicrotask(() => {
      if (heir !== undefined) setCurrent(heir.id, true);
      else {
        setActive(null);
        listEl?.focus();
      }
    });
  };
  createEffect(
    on(rows, (list) => {
      settle(list);
      const waiting = pendingPick;
      if (waiting === null) return;
      // A failed ask drops the waiting pick: a later answer (Retry) never picks on its own.
      if (state() === "error") {
        pendingPick = null;
        return;
      }
      // Only the answer to the text it was pressed on, and only while that is still the text.
      if (stale() || asked().answeredFor !== waiting || query() !== waiting) return;
      // The answer for the typed query is here: the waiting pick takes its current row (set
      // above, after the microtasks queued there).
      pendingPick = null;
      queueMicrotask(() => activate(current() ?? enabled()[0]));
    }),
  );

  // ---- Submenus --------------------------------------------------------------------
  const [submenu, setSubmenu] = createSignal<string | null>(null);
  let hoverTimer = 0;
  const [submenuFocus, setSubmenuFocus] = createSignal(false);
  createEffect(() => { if (props.waiting) clearTimeout(hoverTimer); });
  /** The open submenu's list, so → or Enter on its row moves focus into a submenu hover opened. */
  let submenuApi: MenuListApi | undefined;
  const openSubmenu = (item: MenuItem, focus: boolean): void => {
    clearTimeout(hoverTimer);
    // Already open (hover opened it, focus stayed on its row): the keyboard goes in now.
    if (submenu() === item.id) {
      if (focus) submenuApi?.first();
      return;
    }
    // The focus flag first: the submenu reads it when it is created.
    setSubmenuFocus(focus);
    setSubmenu(item.id);
  };
  onCleanup(() => clearTimeout(hoverTimer));

  // ---- Picking ---------------------------------------------------------------------
  const activate = (item: MenuItem | undefined): boolean => {
    if (props.waiting || item === undefined || item.disabled === true) return false;
    if (item.submenu !== undefined) {
      openSubmenu(item, true);
      return true;
    }
    if (item.id === RETRY_ID) {
      ask(query());
      return true;
    }
    if (item.id === CREATE_ID) {
      const q = query().trim();
      if (filtered() || redactText(q) !== q) return false;
      if (!props.stayOpen) handOff();
      props.create?.run(q);
      if (!props.stayOpen) props.onClose("select");
      return true;
    }
    // An action closes the menu: focus moves to the trigger first, so a dialog the pick
    // opens remembers the trigger, not a row about to leave the document. A pick that keeps
    // the menu open (`keep`) gets its row back.
    const closing = !props.stayOpen && item.kind !== "checkbox";
    if (closing) handOff();
    const keep = props.onSelect(item);
    if (keep !== "keep" && closing) props.onClose("select");
    else if (closing && mode() === "menu") {
      // Its row, or the row now in its place when the pick removed it ("All boards").
      const back = rowEls.has(item.id) ? item.id : active();
      if (back !== null && rowEls.has(back)) setCurrent(back, true);
      else listEl?.focus();
    }
    return true;
  };
  /** Menu mode: focus to the trigger (`returnFocus`) before a pick that may open a dialog. */
  const handOff = (): void => {
    if (mode() === "menu") props.returnFocus?.()?.focus();
  };
  const current = (): MenuItem | undefined => rows().find((item) => item.id === active());
  /**
   * Enter or Space (or a field's Enter): picks the current row, or the first with `first`.
   * Never a stale row: while an async source is still answering an older query, the pick
   * waits for the answer and then takes its first match, or "Create" when nothing matches
   * (so "Create" waits too: the answer may hold the row the user typed). New text or a
   * failed ask drops the waiting pick. Retry asks again at once. A press on a row the user
   * can see picks that row (`activate`).
   */
  const pickCurrent = (first: boolean): boolean => {
    if (props.waiting) return false;
    const item = current() ?? (first ? enabled()[0] : undefined);
    if (stale() && item?.id !== RETRY_ID) {
      if (props.stayOpen || state() === "error") return false;
      pendingPick = query();
      return true;
    }
    return activate(item);
  };

  props.api?.({
    move: moveBy,
    first: () => toEnd(false),
    last: () => toEnd(true),
    pick: () => pickCurrent(false),
    activeId: () => {
      const id = active();
      return id === null ? undefined : rowDomId(id);
    },
    listId,
  });

  // Focus at open (menu mode): the first or last row, or the list itself (opened by click),
  // once the rows are in the document (a popover's portal attaches after its render).
  const focusAtOpen = (): void => {
    if (mode() !== "menu") return;
    if (props.autoFocus === "first") toEnd(false);
    else if (props.autoFocus === "last") toEnd(true);
    else if (props.autoFocus === "checked") {
      const chosen = enabled().find((item) => item.checked === true);
      if (chosen !== undefined) setCurrent(chosen.id, true);
      else if (enabled().length === 0) {
        setPainted(true);
        pendingEnd = "checked";
        listEl?.focus();
      } else toEnd(false);
    }
    else if (props.autoFocus !== "none") listEl?.focus();
  };
  onMount(() => {
    // At once when the list is attached (so a key pressed right after opening lands in it);
    // otherwise on the next frame.
    if (listEl?.isConnected === true) {
      focusAtOpen();
      return;
    }
    const frame = requestAnimationFrame(focusAtOpen);
    onCleanup(() => cancelAnimationFrame(frame));
  });

  const onKeyDown = (e: KeyboardEvent): void => {
    if (mode() !== "menu" || isComposing(e)) return;
    // Only keys that start in this list: a submenu's popover renders inside its row, so a key
    // the submenu leaves alone would otherwise reach this list too (Solid follows the portal).
    if (!(e.target instanceof Node) || listEl?.contains(e.target) !== true) return;
    if (props.waiting) {
      if (e.key !== "Tab") e.preventDefault();
      return;
    }
    // The focused row, when focus is on one (its element tells which).
    const focusedId = e.target instanceof HTMLElement ? e.target.dataset.rowId : undefined;
    if (focusedId !== undefined && focusedId !== active()) setActive(focusedId);
    // A submenu hover opened closes when the keyboard moves off its row.
    const leaveSubmenu = (): void => {
      if (submenu() !== null && submenu() !== active()) setSubmenu(null);
    };
    switch (e.key) {
      case "ArrowDown":
        moveBy(1);
        leaveSubmenu();
        break;
      case "ArrowUp":
        moveBy(-1);
        leaveSubmenu();
        break;
      case "Home":
        toEnd(false);
        leaveSubmenu();
        break;
      case "End":
        toEnd(true);
        leaveSubmenu();
        break;
      case "Enter":
      case " ":
        // Mod+Enter is not a pick: it goes on to the form behind the menu (a dialog's submit).
        if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) return;
        if (e.key === " " && typed() !== "") {
          setTyped(`${typed()} `);
          break;
        }
        if (!pickCurrent(true)) return;
        break;
      case "ArrowRight": {
        const item = current();
        if (item?.submenu === undefined) return;
        openSubmenu(item, true);
        break;
      }
      case "ArrowLeft":
        if (props.nested !== true) return;
        props.onClose("back");
        break;
      case "Escape":
        // A submenu hover opened (focus still on its row) is the innermost layer: it closes
        // alone, and focus stays on the row.
        if (submenu() !== null) {
          setSubmenu(null);
          break;
        }
        // A filter clears first; then the layer closes (the popover handles that).
        if (typed() === "") return;
        setTyped("");
        break;
      case "Backspace":
        if (props.filter === "none" || typed() === "") return;
        setTyped(typed().slice(0, -1));
        break;
      case "Tab":
        if (e.shiftKey && search) {
          search.focus();
          break;
        }
        props.onClose("tab");
        return;
      default:
        // Type-to-filter: a printable key without a modifier.
        if (props.filter === "none" || e.key.length !== 1 || e.ctrlKey || e.metaKey || e.altKey) return;
        setTyped(typed() + e.key);
        setPainted(true);
    }
    e.preventDefault();
    e.stopPropagation();
  };

  // ---- Rows ------------------------------------------------------------------------
  // Rows are keyed by id, so a row whose item changes (a checkbox toggled, a count updated)
  // keeps its element, and with it the keyboard focus.
  const byId = createMemo(() => new Map(rows().map((item) => [item.id, item])));
  const ids = createMemo(() => rows().map((item) => item.id));
  const descriptions = createMemo(() => {
    if (mode() !== "listbox") return [];
    let group: string | undefined;
    let description: string | undefined;
    return rows().map((item) => {
      const key = item.group ?? "";
      if (group !== key) {
        group = key;
        description = item.groupLabel === undefined ? undefined : `${rowDomId(item.id)}:group`;
      }
      return description;
    });
  });
  const Row = (p: { id: string; index: () => number }): JSX.Element => {
    const id = p.id;
    const item = (): MenuItem => byId().get(id) ?? { id, label: "" };
    const isActive = (): boolean => active() === id;
    const hasSub = (): boolean => item().submenu !== undefined;
    const split = (): ReturnType<typeof highlight> => highlight(item().label, query());
    /** The label in parts around a caller's spans, when it gives them. */
    const spanParts = (): Array<{ text: string; match: boolean }> | null => {
      const spans = item().spans;
      if (spans === undefined) return null;
      const label = item().label;
      const parts: Array<{ text: string; match: boolean }> = [];
      let at = 0;
      for (const [start, end] of spans) {
        if (start > at) parts.push({ text: label.slice(at, start), match: false });
        if (end > Math.max(start, at)) parts.push({ text: label.slice(Math.max(start, at), end), match: true });
        at = Math.max(at, end);
      }
      if (at < label.length) parts.push({ text: label.slice(at), match: false });
      return parts;
    };
    const firstInGroup = (): boolean => {
      const prev = rows()[p.index() - 1];
      return prev === undefined || (prev.group ?? "") !== (item().group ?? "");
    };
    const groupDescription = () => descriptions()[p.index()];
    const groupStart = (): boolean => p.index() > 0 && firstInGroup();
    return (
      <>
        <Show when={groupStart()}>
          {/* A listbox owns only options: there the divider is drawing, not a separator. */}
          <div class="ui-menu-divider" role={mode() === "listbox" ? undefined : "separator"} aria-hidden={mode() === "listbox" ? true : undefined} />
        </Show>
        <Show when={firstInGroup() && item().groupLabel !== undefined}>
          <div id={groupDescription()} class="ui-menu-group-label" role={mode() === "listbox" ? undefined : "presentation"} aria-hidden={mode() === "listbox" ? true : undefined} data-testid="menu-group-label">
            {item().groupLabel}
          </div>
        </Show>
        <div
          ref={(el) => {
            rowEls.set(id, el);
            for (const [key, value] of Object.entries(item().data ?? {})) el.setAttribute(`data-${key}`, value);
            onCleanup(() => rowEls.get(id) === el && rowEls.delete(id));
          }}
          id={rowDomId(id)}
          class="ui-menu-row"
          role={rowRole(item(), mode())}
          tabindex={mode() === "menu" ? (isActive() ? 0 : -1) : undefined}
          aria-checked={mode() === "menu" && item().kind !== undefined && item().kind !== "action" ? item().checked === true : undefined}
          aria-describedby={groupDescription()}
          aria-selected={mode() === "listbox" ? item().checked === true || (props.multiple === true ? false : isActive()) : undefined}
          aria-disabled={item().disabled || props.waiting || undefined}
          aria-haspopup={hasSub() ? "menu" : undefined}
          aria-expanded={hasSub() ? submenu() === id : undefined}
          data-row-id={id}
          data-active={isActive() && painted() ? "true" : undefined}
          data-destructive={item().destructive === true ? "true" : undefined}
          data-testid={item().testid}
          title={item().title}
          onClick={() => {
            if (props.waiting) return;
            setCurrent(id, false);
            activate(item());
          }}
          onFocus={() => setActive(id)}
          onMouseMove={() => {
            if (props.waiting) return;
            // A real pointer move takes the current row.
            setPainted(true);
            // A disabled row never takes the current row (or focus), so Enter can't land on one.
            if (active() !== id && item().disabled !== true) setCurrent(id, mode() === "menu");
            clearTimeout(hoverTimer);
            if (hasSub() && submenu() !== id) hoverTimer = window.setTimeout(() => openSubmenu(item(), false), 150);
            else if (!hasSub() && submenu() !== null) hoverTimer = window.setTimeout(() => setSubmenu(null), 250);
          }}
        >
          <Show when={item().kind === "checkbox"}>
            <span class="ui-menu-check" data-checked={item().checked === true ? "true" : "false"} aria-hidden="true">
              <Show when={item().checked === true}>
                <CheckIcon />
              </Show>
            </span>
          </Show>
          <Show when={item().icon}>{(icon) => <span class="ui-menu-icon">{icon()()}</span>}</Show>
          <span class="ui-menu-label">
            <Show
              when={spanParts()}
              fallback={
                <Show when={split()} fallback={item().label}>
                  {(s) => (
                    <>
                      {s().before}
                      <mark class="ui-menu-match">{s().match}</mark>
                      {s().after}
                    </>
                  )}
                </Show>
              }
            >
              {(parts) => <For each={parts()}>{(part) => (part.match ? <mark class="ui-menu-match">{part.text}</mark> : part.text)}</For>}
            </Show>
          </span>
          <Show when={item().count !== undefined}>
            <span class="ui-menu-count">{item().count}</span>
          </Show>
          <Show when={item().kind === "radio" && item().checked === true}>
            <span class="ui-menu-trailing" aria-hidden="true">
              <CheckIcon />
            </span>
          </Show>
          <Show when={item().shortcut !== undefined && !hasSub()}>
            <kbd class="ui-menu-shortcut">{keyLabel(shortcutKey(item().shortcut as string))}</kbd>
          </Show>
          <Show when={hasSub()}>
            <span class="ui-menu-trailing" aria-hidden="true">
              <ChevronRightIcon />
            </span>
          </Show>
        </div>
        <Show when={hasSub() && submenu() === id}>
          <Submenu
            item={item()}
            anchor={() => rowEls.get(id)}
            parent={props.layer}
            returnFocus={props.returnFocus}
            focus={submenuFocus()}
            api={(next) => (submenuApi = next)}
            onSelect={props.onSelect}
            waiting={props.waiting}
            stayOpen={props.stayOpen}
            onClose={(reason) => {
              // Select and Tab close every layer (the top-level menu returns focus to its
              // trigger first); Esc and ← close this one, back to its row.
              if (reason === "select" || reason === "tab") props.onClose(reason);
              setSubmenu(null);
              if (reason === "escape" || reason === "back") setCurrent(id, true);
            }}
          />
        </Show>
      </>
    );
  };

  return (
    <div
      class="ui-menu"
      data-testid={props.testid}
      // Listbox mode: focus stays in the caller's field, so a press on a row (Retry too) never
      // takes it (a pick by pointer leaves the field focused).
      onPointerDown={(e) => mode() === "listbox" && e.preventDefault()}
    >
      <Show when={props.searchLabel}>
        {(label) => <div onKeyDown={(e) => {
          if (e.isComposing || props.waiting) return;
          if (e.key === "Tab" && e.shiftKey && e.target === search) return props.onClose("tab");
          if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && (e.key !== "Tab" || e.shiftKey)) return;
          toEnd(e.key === "ArrowUp");
          e.preventDefault();
        }}>
          <SearchField label={label()} placeholder={label()} ref={(input) => (search = input)}
            readOnly={props.waiting}
            normalize={normalize}
            value={typed()} onEnter={() => {
              if (typed().trim() && state() !== "error") pickCurrent(true);
            }} onInput={setTyped} />
        </div>}
      </Show>
      <Show when={!props.searchLabel && mode() === "menu" && typed() !== ""}>
        <div class="ui-menu-filter" aria-live="polite">
          <span class="ui-menu-filter-label">Filter</span> {typed()}
        </div>
      </Show>
      <Show when={state() === "error"}>
        {/* Shown with or without rows: a failed ask keeps the earlier rows, which may be stale;
            the list's last row is Retry, which the keyboard reaches like any row. */}
        <p class="ui-menu-state" role="status" data-state="error">
          Could not load the options.
        </p>
      </Show>
      <div
        ref={listEl}
        id={listId}
        class="ui-menu-list"
        role={mode() === "listbox" ? "listbox" : "menu"}
        aria-label={props.label}
        aria-multiselectable={mode() === "listbox" && props.multiple === true ? true : undefined}
        aria-busy={state() === "loading" ? true : undefined}
        tabindex={mode() === "menu" ? -1 : undefined}
        onKeyDown={onKeyDown}
      >
        <For each={ids()}>{(id, index) => <Row id={id} index={index} />}</For>
      </div>
      <Show when={rows().length === 0}>
        <p class="ui-menu-state" role="status" data-state={state()}>
          {state() === "loading" ? "Loading…" : (props.emptyText ?? "No matches")}
        </p>
      </Show>
      <Show when={state() === "loading" && rows().length > 0}>
        <p class="ui-menu-state" role="status" data-state="loading">
          Loading…
        </p>
      </Show>
      <Show when={props.footer !== undefined || matched().length > shown().length}>
        <div class="ui-menu-footer">
          <Show when={props.footer} fallback={`Showing ${shown().length} of ${matched().length}: type to filter`}>
            {(footer) => footer()({ shown: shown().length, total: matched().length, query: query() })}
          </Show>
        </div>
      </Show>
      <Show when={props.stayOpen && !props.nested}>
        <p class="ui-menu-state ui-menu-notice" role="status">{props.waiting ? "Saving…" : props.notice}</p>
      </Show>
    </div>
  );
}

/** A row's submenu: its own list in a popover beside the row. */
function Submenu(p: {
  item: MenuItem;
  anchor: () => HTMLElement | undefined;
  parent: string | undefined;
  returnFocus: MenuListProps["returnFocus"];
  focus: boolean;
  api: (api: MenuListApi) => void;
  onSelect: MenuListProps["onSelect"];
  waiting?: boolean;
  stayOpen?: boolean;
  onClose: (reason: CloseReason) => void;
}): JSX.Element {
  const layer = uid("layer");
  // Opened from the keyboard (→, Enter): its first row takes focus. Opened by hover: focus
  // stays on the parent row (WAI-ARIA, Linear), so ↓ still moves in the parent menu.
  return (
    <Popover open anchor={p.anchor} placement="right-start" parent={p.parent} layer={layer} onClose={p.onClose} dismissable={() => !p.waiting}>
      <MenuList items={p.item.submenu as MenuSource} label={p.item.label} layer={layer} nested autoFocus={p.focus ? "first" : "none"} returnFocus={p.returnFocus} api={p.api} onSelect={p.onSelect} onClose={p.onClose} waiting={p.waiting} stayOpen={p.stayOpen} />
    </Popover>
  );
}

export interface MenuProps extends Omit<MenuListProps, "mode" | "onClose" | "layer" | "nested" | "returnFocus"> {
  open: boolean;
  /** Close the menu (the caller owns the open state). */
  onOpenChange: (open: boolean) => void;
  /** The trigger, a point (right-click) or a row (opened by a shortcut on the focused item). */
  anchor: () => Element | Rect | undefined;
  placement?: Placement;
  /** Focus goes back here when the menu closes from the keyboard or a pick (the trigger). */
  returnFocus?: () => HTMLElement | undefined;
  /** A testid for the popover layer. */
  layerTestid?: string;
}

/** A menu in a popover: anchored to a trigger, a point or the focused item. */
export function Menu(props: MenuProps): JSX.Element {
  const layer = uid("layer");
  const close = (reason: CloseReason): void => {
    // Tab: the trigger takes focus before the layer unmounts, and the browser's own Tab
    // then moves on from it (the layer is portaled to the end of the document).
    if (reason === "tab") props.returnFocus?.()?.focus();
    props.onOpenChange(false);
    // From the keyboard or a pick, focus returns to the trigger; an outside press leaves it where it went.
    if (reason === "escape" || reason === "select" || reason === "back") props.returnFocus?.()?.focus();
  };
  return (
    <Popover open={props.open} anchor={props.anchor} placement={props.placement} layer={layer} onClose={close} testid={props.layerTestid} class={props.pinSearch ? "ui-menu-pin-search" : undefined} dismissable={() => !props.waiting}>
      <MenuList {...props} layer={layer} mode="menu" onClose={close} returnFocus={props.returnFocus} />
    </Popover>
  );
}

export interface MenuButtonProps extends Omit<MenuProps, "open" | "onOpenChange" | "anchor" | "returnFocus" | "autoFocus" | "api"> {
  /** The trigger's content (its label, a summary). */
  children: JSX.Element;
  /** The trigger's accessible name, when its content is not one. */
  triggerLabel?: string;
  /** The trigger's look (a Button variant): `ghost` in toolbars, `secondary` elsewhere. */
  variant?: "ghost" | "secondary";
  size?: "sm" | "md";
  triggerTestid?: string;
  triggerClass?: string;
}

/**
 * A menu button (WAI-ARIA): a trigger with `aria-haspopup`, `aria-expanded`
 * and `aria-controls` that opens its `Menu`. Enter, Space or Down opens on
 * the first row, Up on the last; a click opens with the list focused (its
 * first arrow paints the current row). Esc or a pick returns focus here.
 */
export function MenuButton(props: MenuButtonProps): JSX.Element {
  const [open, setOpen] = createSignal(false);
  const [openedWith, setOpenedWith] = createSignal<"first" | "last" | "list">("list");
  const menuTestid = (): string | undefined => props.layerTestid;
  const [list, setList] = createSignal<MenuListApi | undefined>(undefined);
  let trigger: HTMLButtonElement | undefined;
  const show = (how: "first" | "last" | "list"): void => {
    setOpenedWith(how);
    setOpen(true);
  };
  return (
    <>
      <button
        ref={trigger}
        type="button"
        class={`ui-button ui-menu-trigger${props.triggerClass ? ` ${props.triggerClass}` : ""}`}
        data-variant={props.variant ?? "ghost"}
        data-size={props.size ?? "sm"}
        data-testid={props.triggerTestid}
        aria-label={props.triggerLabel}
        aria-haspopup="menu"
        aria-expanded={open()}
        aria-controls={open() ? list()?.listId : undefined}
        onClick={() => (open() ? setOpen(false) : show("list"))}
        onKeyDown={(e) => {
          // Open (focus came back here, or the menu was opened by a click and focus stayed):
          // the arrows go into the list and Esc closes it.
          if (open() && (e.key === "ArrowDown" || e.key === "ArrowUp" || e.key === "Escape")) {
            e.preventDefault();
            e.stopPropagation();
            if (e.key === "Escape") setOpen(false);
            else list()?.[e.key === "ArrowDown" ? "first" : "last"]();
          } else if (e.key === "ArrowDown" || ((e.key === "Enter" || e.key === " ") && !open())) {
            e.preventDefault();
            show("first");
          } else if (e.key === "ArrowUp") {
            e.preventDefault();
            show("last");
          }
        }}
      >
        {props.children}
        <span class="ui-menu-trigger-chevron" aria-hidden="true">
          <ChevronDownIcon />
        </span>
      </button>
      <Menu {...props} open={open()} onOpenChange={setOpen} anchor={() => trigger} returnFocus={() => trigger} autoFocus={openedWith()} layerTestid={menuTestid()} api={(next) => setList(() => next)} />
    </>
  );
}
