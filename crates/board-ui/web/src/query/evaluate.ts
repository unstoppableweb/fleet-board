// The card evaluator ("Live membership"): decides a resolved
// filter from an item card alone, so an event can add a card to a list or drop
// it without asking the daemon again. A server-only condition leaves the
// answer open (`null`) unless another condition already decides it.
//
// Must agree with `board_core::filter::eval`: both run the shared vectors in
// crates/board-core/tests/vectors/filter-eval.json (evaluate.test.ts).
import { recipientIds, type ItemCard } from "../api/types";
import type { DueValue, ResolvedCondition, ResolvedFilter } from "./filter";

const PRIORITY_ORDER = ["unknown", "none", "low", "medium", "high", "urgent"];
const rank = (priority: string | undefined): number => Math.max(0, PRIORITY_ORDER.indexOf(priority ?? "none"));

function single(op: string, value: string | undefined, set: readonly string[]): boolean | null {
  switch (op) {
    case "is":
    case "any_of":
    case "prefix":
      return value !== undefined && set.includes(value);
    case "is_not":
    case "none_of":
      return !(value !== undefined && set.includes(value));
    case "empty":
      return value === undefined;
    case "not_empty":
      return value !== undefined;
    default:
      return null;
  }
}

function many(op: string, have: readonly string[], want: readonly string[]): boolean | null {
  const any = have.some((h) => want.includes(h));
  switch (op) {
    case "is":
    case "any_of":
      return any;
    case "is_not":
    case "none_of":
      return !any;
    case "empty":
      return have.length === 0;
    case "not_empty":
      return have.length > 0;
    default:
      return null;
  }
}

function flag(op: string, value: boolean): boolean | null {
  return op === "true" ? value : op === "false" ? !value : null;
}

function time(op: string, at: number | undefined, bounds: readonly number[]): boolean | null {
  const bound = bounds[0];
  if (bound === undefined) return null;
  if (op === "before") return at !== undefined && at < bound;
  if (op === "after") return at !== undefined && at > bound;
  return null;
}

const strings = (condition: ResolvedCondition): string[] => {
  const v = condition.values;
  return v.type === "none" || v.type === "labels" || v.type === "times" || v.type === "seconds" || v.type === "estimates" || v.type === "dues" ? [] : v.values;
};

function holds(condition: ResolvedCondition, card: ItemCard): boolean | null {
  if (condition.class === "server") return null;
  const { op } = condition;
  const values = strings(condition);
  switch (condition.field) {
    case "status":
      return single(op, card.status_id, values);
    case "status_category":
      return single(op, card.status_category, values);
    case "owner":
      return single(op, card.owner?.id, values);
    case "creator":
      return single(op, card.created_by.id, values);
    case "subscriber":
      return many(op, card.subscriber_ids ?? [], values);
    case "waiting_on":
      return many(op, recipientIds(card), values);
    case "project":
      return single(op, card.project_id, values);
    case "parent":
      return single(op, card.parent_id, values);
    case "board":
      return single(op, card.board_id, values);
    case "priority": {
      const bound = values[0];
      if (op === "at_least") return bound === undefined ? null : rank(card.priority) >= rank(bound);
      if (op === "at_most") return bound === undefined ? null : rank(card.priority) <= rank(bound);
      return single(op, card.priority ?? "none", values);
    }
    // The due date: `YYYY-MM-DD` text compares in calendar order. An
    // item with no due date matches no value and no comparison; `overdue`
    // and `soon` skip a completed item (one with a completion time).
    case "due": {
      const dues = condition.values.type === "dues" ? condition.values.values : [];
      const due = card.due;
      const completed = card.completed_at !== undefined;
      const hit = (v: DueValue): boolean => {
        if (due === undefined) return false;
        if (v.kind === "day") return due === v.date;
        if (v.kind === "overdue") return !completed && due < v.today;
        return !completed && v.from <= due && due <= v.to;
      };
      const bound = dues[0]?.kind === "day" ? dues[0].date : undefined;
      switch (op) {
        case "is":
        case "any_of":
          return dues.some(hit);
        case "is_not":
        case "none_of":
          return !dues.some(hit);
        case "empty":
          return due === undefined;
        case "not_empty":
          return due !== undefined;
        case "at_least":
          return bound === undefined ? null : due !== undefined && due >= bound;
        case "at_most":
          return bound === undefined ? null : due !== undefined && due <= bound;
        default:
          return null;
      }
    }
    // The estimate: an item with no estimate matches no comparison.
    case "estimate": {
      const points = condition.values.type === "estimates" ? condition.values.values : [];
      const bound = points[0];
      if (op === "at_least") return bound === undefined ? null : card.estimate !== undefined && card.estimate >= bound;
      if (op === "at_most") return bound === undefined ? null : card.estimate !== undefined && card.estimate <= bound;
      return single(op, card.estimate === undefined ? undefined : String(card.estimate), points.map(String));
    }
    case "label": {
      const slots = condition.values.type === "labels" ? condition.values.values : [];
      const labels = card.labels ?? [];
      const hits = (slot: string[]): boolean => slot.some((id) => labels.includes(id));
      if (op === "includes_any") return slots.some(hits);
      if (op === "includes_all") return slots.every(hits);
      if (op === "includes_none") return !slots.some(hits);
      if (op === "empty") return labels.length === 0;
      if (op === "not_empty") return labels.length > 0;
      return null;
    }
    case "blocked":
      return flag(op, (card.open_deps ?? 0) > 0);
    case "has_pr":
      return flag(op, (card.pull_requests ?? []).length > 0);
    case "has_attachments":
      return flag(op, (card.attachment_count ?? 0) > 0);
    case "has_subtasks":
      return flag(op, (card.child_count ?? 0) > 0);
    case "pr":
      return many(op, card.pull_requests ?? [], values);
    case "repo":
      return many(op, (card.pull_requests ?? []).map((pr) => pr.split("#")[0] ?? pr), values);
    case "field": {
      if (condition.key === undefined) return null;
      const fields = (card.fields ?? {}) as Record<string, string>;
      // Own keys only: `constructor` or `toString` must not read Object's.
      const value = Object.hasOwn(fields, condition.key) ? fields[condition.key] : undefined;
      return single(op, value, values);
    }
    case "created":
    case "updated":
    case "status_changed":
    case "completed": {
      const at = { created: card.created_at, updated: card.updated_at, status_changed: card.status_changed_at, completed: card.completed_at }[condition.field];
      if (condition.values.type === "none") return single(op, at === undefined ? undefined : String(at), []);
      return time(op, at, condition.values.type === "times" ? condition.values.values : []);
    }
    default:
      return null;
  }
}

/** `true` or `false` when the card decides the filter; `null` when a server-only condition leaves it open. */
export function evaluate(filter: ResolvedFilter, card: ItemCard): boolean | null {
  let unknown = false;
  for (const term of filter.all ?? []) {
    let value: boolean | null;
    if ("any" in term) {
      let anyUnknown = false;
      let hit = false;
      for (const condition of term.any) {
        const result = holds(condition, card);
        if (result === true) {
          hit = true;
          break;
        }
        if (result === null) anyUnknown = true;
      }
      value = hit ? true : anyUnknown ? null : false;
    } else {
      value = holds(term, card);
    }
    if (value === false) return false;
    if (value === null) unknown = true;
  }
  return unknown ? null : true;
}
