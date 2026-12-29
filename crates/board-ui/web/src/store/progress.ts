// A project's progress, from its task cards (the project page's Overview):
// the counts, the tasks per owner, and the day series the burndown draws.
// Pure and framework-agnostic, so it is unit-tested. Built on the client
// because the wire has no progress history: a reopened task counts only its
// last completion, and a task moved into the project counts from its creation.

/** Tasks the project page reads at most; past it, progress counts these and says so. */
export const PROGRESS_CAP = 2000;

/** What progress reads of a task card. */
export interface ProgressTask {
  /** The status category (`active`, `review`, `done`, …). */
  category: string;
  /** Unix milliseconds. */
  created_at: number;
  completed_at?: number | undefined;
  owner?: { id: string; name: string } | undefined;
}

export interface ProgressCounts {
  /** Every task. */
  scope: number;
  /** In an `active` or `review` category. */
  started: number;
  /** In the `done` category. */
  completed: number;
}

export function progressCounts(tasks: readonly ProgressTask[]): ProgressCounts {
  let started = 0;
  let completed = 0;
  for (const task of tasks) {
    if (task.category === "active" || task.category === "review") started += 1;
    else if (task.category === "done") completed += 1;
  }
  return { scope: tasks.length, started, completed };
}

export function milestonePercent(counts: Pick<ProgressCounts, "scope" | "completed">): number {
  return counts.scope <= 0 ? 0 : Math.round((counts.completed / counts.scope) * 100);
}

/** One owner's task count; `id` null is "No owner". */
export interface OwnerCount {
  id: string | null;
  name: string;
  count: number;
}

/** Tasks per owner, the most first (ties by name), "No owner" among them by its count. */
export function ownerCounts(tasks: readonly ProgressTask[]): OwnerCount[] {
  const byId = new Map<string | null, OwnerCount>();
  for (const task of tasks) {
    const id = task.owner?.id ?? null;
    const held = byId.get(id);
    if (held !== undefined) held.count += 1;
    else byId.set(id, { id, name: task.owner?.name ?? "No owner", count: 1 });
  }
  return [...byId.values()].sort((a, b) => b.count - a.count || a.name.localeCompare(b.name));
}

/** One day of the burndown: tasks created by that day's end (scope), and completed by then. */
export interface DayPoint {
  /** The day's local midnight, Unix milliseconds. */
  day: number;
  scope: number;
  completed: number;
}

/** Most points the series has: a longer span steps over days (the last day always shows). */
export const MAX_POINTS = 120;

/** Local midnight of `at`, `days` days later. Calendar days, so a daylight-saving change never shifts a day. */
function dayStart(at: number, days = 0): number {
  const d = new Date(at);
  return new Date(d.getFullYear(), d.getMonth(), d.getDate() + days).getTime();
}

/** A `YYYY-MM-DD` date (a project's target) as its local midnight; undefined when malformed. */
export function dateDay(date: string): number | undefined {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(date);
  return m === null ? undefined : new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3])).getTime();
}

/**
 * The day series from `start`'s day to `end`'s day, both included (`end`
 * before `start` gives the one day of `start`): the project's created_at to
 * its target date or today, whichever is later.
 */
export function daySeries(tasks: readonly ProgressTask[], start: number, end: number): DayPoint[] {
  const first = dayStart(start);
  const last = Math.max(first, dayStart(end));
  // Whole calendar days between them (a daylight-saving day is 23 or 25 hours).
  const span = Math.round((last - first) / 86_400_000);
  const step = Math.max(1, Math.ceil(span / (MAX_POINTS - 1)));
  const created = tasks.map((t) => t.created_at).sort((a, b) => a - b);
  const done = tasks.flatMap((t) => (t.completed_at === undefined ? [] : [t.completed_at])).sort((a, b) => a - b);
  const points: DayPoint[] = [];
  let c = 0;
  let d = 0;
  for (let i = 0; ; i = Math.min(i + step, span)) {
    const until = dayStart(first, i + 1);
    while (c < created.length && (created[c] as number) < until) c += 1;
    while (d < done.length && (done[d] as number) < until) d += 1;
    points.push({ day: dayStart(first, i), scope: c, completed: d });
    if (i === span) break;
  }
  return points;
}
