// The UI's hash routes. Framework-agnostic so they are unit-tested.
import type { ItemKind } from "./api/types";
import { redactText } from "./safeLinks";

export interface BoardRoute {
  kind: ItemKind;
  slug: string;
  /** The board-local number of the item whose detail panel is open, if any. */
  item?: number;
  /** The attachment previewed over that item's panel (`…/i/<number>[/<tab>]/a/<att_…>`), if any. */
  attachment?: string;
  /**
   * The board's settings page (`#/b/<slug>/settings[/<section>]`, over the
   * task view's key): its section, "" for the first one.
   */
  settings?: string;
  /** A project page's tab other than Overview (`…/projects/i/<number>/activity` or `/tasks`). */
  tab?: ProjectTab;
}

/** A project page's tabs that have an address of their own (Overview is the item's address). */
export type ProjectTab = "activity" | "tasks";

/** The address of a board view: tasks at `#/b/<slug>`, projects at `#/b/<slug>/projects`. */
export function boardHash(slug: string, kind: ItemKind): string {
  return `#/b/${encodeURIComponent(slug)}${kind === "project" ? "/projects" : ""}`;
}

/** An item's address: the project tab, if any, comes before the attachment preview. */
export function itemHash(slug: string, kind: ItemKind, item: number, tab?: ProjectTab, attachment?: string): string {
  return `${boardHash(slug, kind)}/i/${item}${kind === "project" && tab ? `/${tab}` : ""}${attachment ? `/a/${attachment}` : ""}`;
}

export function panelItemHash(board: { slug: () => string; addressBoard?: string | undefined }, kind: ItemKind, item: number, tab?: ProjectTab, attachment?: string): string {
  return itemHash(board.addressBoard ?? board.slug(), kind, item, tab, attachment);
}

/** The address of a board's settings page, or one of its sections: `#/b/<slug>/settings[/<section>]`. */
export function settingsHash(slug: string, section?: string): string {
  return `${boardHash(slug, "task")}/settings${section ? `/${section}` : ""}`;
}

/** Longest search a view takes (code points), typed or from the address. */
export const QUERY_MAX = 256;

/**
 * The search a hash carries (`…?q=login`): the omni-search's
 * free-text criterion, kept in the address so a filtered view is linkable.
 * One criterion today; the filter text can carry it later.
 */
export function hashQuery(hash: string): string {
  const at = hash.indexOf("?");
  if (at < 0) return "";
  try {
    // Capped like the search field: a crafted link's query never gets longer
    // than one a human can type, so the filter's cost stays bounded.
    // Redacted (gate G3): the search box, the filter and the address it
    // rewrites never carry a token from a crafted link. The whole value
    // first, so the cap never cuts a token into a part the redactor can't
    // see, and again after the cut.
    const value = new URLSearchParams(hash.slice(at + 1)).get("q") ?? "";
    return redactText(Array.from(redactText(value)).slice(0, QUERY_MAX).join(""));
  } catch {
    return "";
  }
}

/** `hash` with its search replaced by `query` (none when blank). */
export function withQuery(hash: string, query: string): string {
  const at = hash.indexOf("?");
  const path = at < 0 ? hash : hash.slice(0, at);
  return query.trim() === "" ? path : `${path}?${new URLSearchParams({ q: query }).toString()}`;
}

/** The hash without its search, for the route patterns. */
const pathOf = (hash: string): string => {
  const at = hash.indexOf("?");
  return at < 0 ? hash : hash.slice(0, at);
};

/** The board view a hash names (with an open item), or null for the board picker. */
export function parseRoute(rawHash: string): BoardRoute | null {
  const hash = pathOf(rawHash);
  const match = /^#\/b\/([^/?&#]+)(?:(\/settings)(?:\/([a-z]{1,32}))?|(\/projects)?(?:\/i\/([1-9][0-9]{0,15})(?:\/(activity|tasks))?(?:\/a\/(att_[0-9A-Za-z]{1,64}))?)?)\/?$/.exec(hash);
  // Only a project page has tabs.
  if (!match?.[1] || (match[6] !== undefined && !match[4])) return null;
  try {
    // A slug is lowercase letters, digits and `-`, which redaction never
    // changes; an unknown slug that holds a token reaches no link (gate G3).
    const route: BoardRoute = { kind: match[4] ? "project" : "task", slug: redactText(decodeURIComponent(match[1])) };
    if (match[2]) route.settings = match[3] ?? "";
    const item = match[5] === undefined ? undefined : Number(match[5]);
    if (item !== undefined && Number.isSafeInteger(item)) {
      route.item = item;
      if (match[6]) route.tab = match[6] as ProjectTab;
      if (match[7]) route.attachment = match[7];
    }
    return route;
  } catch {
    return null;
  }
}

/**
 * Where an open item really is, when its route is stale: the card's board
 * and number unless both match the route's (a moved task, or an old number
 * resolved through an alias, on another board or on the same one); null when
 * the route is current.
 */
export function movedRoute(card: { board_id: string; number: number }, board: string, number: number): { board: string; number: number } | null {
  return card.board_id === board && card.number === number ? null : { board: card.board_id, number: card.number };
}

/**
 * One key per view, so a change of board or of kind remounts the view (an
 * item does not, and neither does the settings page: it shares the task
 * view's key, so its controller and stream).
 */
export function routeKey(route: BoardRoute | null): string | null {
  return route === null ? null : `${route.kind} ${route.slug}`;
}

export function parseRouteKey(key: string): BoardRoute {
  const space = key.indexOf(" ");
  return { kind: key.slice(0, space) === "project" ? "project" : "task", slug: key.slice(space + 1) };
}

/** The unified view (every readable board's tasks), with an item panel open on one of them. */
export interface UnifiedRoute {
  item?: { slug: string; number: number; attachment?: string };
}

/** The unified view's address: `#/unified`. */
export const UNIFIED_HASH = "#/unified";

/** An item's panel over the unified view: `#/unified/b/<slug>/i/<number>`. */
export function unifiedItemHash(slug: string, item: number, base = UNIFIED_HASH): string {
  return `${base}/b/${encodeURIComponent(slug)}/i/${item}`;
}

/**
 * The unified view (`#/unified`), or with `view` "waiting" the "Waiting on
 * you" view (`#/waiting`), that a hash names, with its item and the
 * attachment previewed over it; null for any other address.
 */
export function parseUnifiedRoute(rawHash: string, view: "unified" | "mine" | "waiting" = "unified"): UnifiedRoute | null {
  const hash = pathOf(rawHash);
  const match = /^#\/(unified|mine|waiting)(?:\/b\/([^/?&#]+)\/i\/([1-9][0-9]{0,15})(?:\/a\/(att_[0-9A-Za-z]{1,64}))?)?\/?$/.exec(hash);
  if (!match || match[1] !== view) return null;
  if (match[2] === undefined || match[3] === undefined) return {};
  try {
    const number = Number(match[3]);
    if (!Number.isSafeInteger(number)) return {};
    return { item: { slug: redactText(decodeURIComponent(match[2])), number, ...(match[4] ? { attachment: match[4] } : {}) } };
  } catch {
    return {};
  }
}


const ITEM_SUFFIX = /(\/i\/[1-9][0-9]{0,15}|\/projects\/i\/[1-9][0-9]{0,15}\/(?:activity|tasks))(?:\/a\/(att_[0-9A-Za-z]{1,64}))?\/?$/;

/** The attachment a board or unified item address previews, or null. */
export function attachmentInHash(rawHash: string): string | null {
  return ITEM_SUFFIX.exec(pathOf(rawHash))?.[2] ?? null;
}

/**
 * An item address with its previewed attachment set (or, with null,
 * removed): what the address bar shows while a preview is open, so a copied
 * link reopens it. Any other address comes back unchanged.
 */
export function withAttachment(rawHash: string, attachment: string | null): string {
  // The search (`?q=`) follows the path and is kept as it is.
  const hash = pathOf(rawHash);
  const search = rawHash.slice(hash.length);
  const match = ITEM_SUFFIX.exec(hash);
  if (!match?.[1]) return rawHash;
  const bare = hash.slice(0, match.index) + match[1];
  return (attachment === null ? bare : `${bare}/a/${attachment}`) + search;
}
