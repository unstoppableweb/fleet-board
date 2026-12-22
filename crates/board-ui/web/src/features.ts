// Manifest feature checks the board view needs at first paint. They live
// here, not in the panels they gate, so importing one does not pull a lazily
// loaded panel's module into the entry chunk (docs/agents/web.md, "Bundle
// budget").
import { ATTACHMENTS_FEATURE, SUBSCRIPTION_LEVELS_FEATURE, TITLE_SEARCH_FEATURE, type Manifest } from "./api/types";
import { isApiError } from "./api/client";

/** The manifest feature behind task dependencies and the blocked badge. */
export const DEPENDENCIES_FEATURE = "task.dependencies";

export function allowsBoardSelfJoin(features?: readonly string[]): boolean {
  return !features?.includes("board.join_requires_grant");
}

export function boardMembershipGuidance(local: string, selfJoinAllowed: boolean, refusal?: unknown): string {
  return allowsBoardSelfJoinAfterRefusal(selfJoinAllowed, refusal) ? local : "Ask a board administrator for access.";
}

export function allowsBoardSelfJoinAfterRefusal(selfJoinAllowed: boolean, refusal: unknown): boolean {
  return selfJoinAllowed && (!isApiError(refusal) || refusal.details?.self_join_allowed !== false);
}

export function hasDependencies(manifest: Manifest | null): boolean {
  return manifest?.features.includes(DEPENDENCIES_FEATURE) ?? false;
}

export function hasSubscriptionLevels(manifest: Manifest | null): boolean {
  return manifest?.features.includes(SUBSCRIPTION_LEVELS_FEATURE) ?? false;
}

/** Whether the daemon offers the history phase's `activity` method. */
export function hasActivity(manifest: Manifest | null): boolean {
  return (manifest?.features.includes("activity") || manifest?.methods.includes("activity")) ?? false;
}

/** Whether the daemon offers attachments. */
export function hasAttachments(manifest: Manifest | null): boolean {
  return manifest?.features.includes(ATTACHMENTS_FEATURE) ?? false;
}

/** Whether the daemon supports the delete_board method. */
export function hasDeleteBoard(manifest: Manifest | null): boolean {
  return manifest?.methods.includes("delete_board") ?? false;
}

/** Whether the daemon supports the find_items method. */
export function hasFindItems(manifest: Manifest | null): boolean {
  return manifest?.methods.includes("find_items") ?? false;
}

/** Whether the daemon supports item title search (feature item.title_search and method find_items). */
export function hasTitleSearch(manifest: Manifest | null): boolean {
  return (manifest?.features.includes(TITLE_SEARCH_FEATURE) ?? false) && hasFindItems(manifest);
}

export const QUERY_FEATURE = "query";

/** Whether the daemon offers server-side filter queries (`query_items` grouped and `facet_counts`). */
export function hasQueryFeature(manifest: Manifest | null): boolean {
  return manifest?.features.includes(QUERY_FEATURE) ?? false;
}

export function hasFavorites(manifest: Manifest | null): boolean {
  return !!manifest?.features.includes("favorites.v1") &&
    ["list_favorites", "favorite", "unfavorite"].every((method) => manifest.methods.includes(method));
}

export function hasFavoritesView(manifest: Manifest | null): boolean {
  return hasFavorites(manifest) && !!manifest?.features.includes(QUERY_FEATURE) && manifest.methods.includes("query_items");
}
