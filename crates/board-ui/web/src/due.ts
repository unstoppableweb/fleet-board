// Due dates: a calendar date `YYYY-MM-DD` with no
// time and no time zone, the same for every reader. "Overdue" (before today)
// and "due soon" (today to 7 days after it) compare it with the reader's own
// local date, as the CLI does. A completed item gets no mark (Linear's rule).
import { createSignal, type Accessor } from "solid-js";

const ISO = /^(\d{4})-(\d{2})-(\d{2})$/;
const DAY_MS = 86_400_000;
/** A date up to this many days after today is "due soon" (board-core `DueDate::SOON_DAYS`). */
export const SOON_DAYS = 7;
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

const pad = (n: number): string => String(n).padStart(2, "0");

/** Days since 1970-01-01 of a valid date (1970-01-01 to 9999-12-31), else undefined. */
export function dueDays(due: string): number | undefined {
  const m = ISO.exec(due);
  if (!m) return undefined;
  const [year, month, day] = [Number(m[1]), Number(m[2]), Number(m[3])];
  if (year < 1970 || month < 1 || month > 12 || day < 1) return undefined;
  const at = Date.UTC(year, month - 1, day);
  const back = new Date(at);
  return back.getUTCMonth() === month - 1 && back.getUTCDate() === day ? Math.round(at / DAY_MS) : undefined;
}

/** The date `days` days after 1970-01-01, `YYYY-MM-DD`. */
export function dueFromDays(days: number): string {
  const d = new Date(days * DAY_MS);
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}`;
}

/** The reader's local date, `YYYY-MM-DD`. */
export function localToday(now: Date = new Date()): string {
  return `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
}

let today: Accessor<string> | undefined;
/** Today as a signal that changes at local midnight (started on first use). */
export function todaySignal(): Accessor<string> {
  if (today) return today;
  const [value, set] = createSignal(localToday());
  const next = (): void => {
    const now = new Date();
    const midnight = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1);
    setTimeout(() => {
      set(localToday());
      next();
    }, midnight.getTime() - now.getTime() + 1000);
  };
  next();
  today = value;
  return value;
}

export type DueMark = "overdue" | "soon";

/** The mark for `due` against `today`; none for a completed item, no date or an invalid one. */
export function dueMark(due: string | undefined, today: string, completed: boolean): DueMark | undefined {
  if (completed || due === undefined) return undefined;
  const at = dueDays(due);
  const now = dueDays(today);
  if (at === undefined || now === undefined) return undefined;
  if (at < now) return "overdue";
  return at - now <= SOON_DAYS ? "soon" : undefined;
}

/** "Nov 20", with the year when it is not this year: "Jan 31, 2027". An invalid value shows as is. */
export function dueLabel(due: string, today: string): string {
  const m = ISO.exec(due);
  if (!m || dueDays(due) === undefined) return due;
  const label = `${MONTHS[Number(m[2]) - 1]} ${Number(m[3])}`;
  return m[1] === today.slice(0, 4) ? label : `${label}, ${m[1]}`;
}
