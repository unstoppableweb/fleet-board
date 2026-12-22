// The resolved filter structure, as `parse_filter`
// returns it and `query_items` runs it: AND-ed terms of conditions and one
// level of OR groups, each value set resolved to ids. Mirrors
// `board_core::filter::resolve` (crates/board-core/src/filter/resolve.rs).
import type { ItemCard } from "../api/types";

export type FilterField =
  | "status" | "status_category" | "owner" | "creator" | "subscriber" | "waiting_on" | "mentioned"
  | "project" | "parent" | "board" | "priority" | "estimate" | "due" | "label" | "blocked" | "has_pr" | "has_attachments"
  | "has_subtasks" | "pr" | "repo" | "field" | "title" | "created" | "updated" | "status_changed"
  | "completed" | "stale" | "owner_state" | "favorite";

export type FilterOp =
  | "is" | "is_not" | "any_of" | "none_of" | "empty" | "not_empty" | "prefix" | "at_least" | "at_most"
  | "includes_any" | "includes_all" | "includes_none" | "contains" | "before" | "after" | "true" | "false"
  | "longer_than";

/** Whether an item card alone decides a condition, or only the daemon can. */
export type PredicateClass = "card" | "server";

export type ResolvedValues =
  | { type: "none" }
  | { type: "statuses" | "agents" | "items" | "boards" | "pull_requests" | "repos" | "field_values" | "text" | "categories" | "priorities" | "owner_states"; values: string[] }
  | { type: "labels"; values: string[][] }
  | { type: "times"; values: number[] }
  /** Estimates in points. */
  | { type: "estimates"; values: number[] }
  /** Due date values: a day, or overdue and soon resolved against the reference date. */
  | { type: "dues"; values: DueValue[] }
  | { type: "seconds"; values: number };

export interface ResolvedCondition {
  field: FilterField;
  key?: string;
  op: FilterOp;
  values: ResolvedValues;
  class: PredicateClass;
}

export type ResolvedTerm = ResolvedCondition | { any: ResolvedCondition[] };

export interface ResolvedFilter {
  all?: ResolvedTerm[];
}

/** Every condition, including those inside OR groups. */
export function conditions(filter: ResolvedFilter): ResolvedCondition[] {
  return (filter.all ?? []).flatMap((term) => ("any" in term ? term.any : [term]));
}

export type { ItemCard };

/** One resolved due date value; `overdue` and `soon` hold only for an item with no completion time. */
export type DueValue = { kind: "day"; date: string } | { kind: "overdue"; today: string } | { kind: "soon"; from: string; to: string };
