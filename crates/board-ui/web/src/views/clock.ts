// One shared minute clock for relative times on cards ("active 3h ago") and
// the stale filter: a single interval for the page, however many cards read
// it, instead of a timer per card.
import { createSignal } from "solid-js";
import { ago } from "./Inbox";

const [minute, setMinute] = createSignal(Date.now());
let timer: ReturnType<typeof setInterval> | undefined;

/** The current time, re-read (and re-notifying its readers) once a minute. Tracked. */
export function minuteNow(): number {
  timer ??= setInterval(() => setMinute(Date.now()), 60_000);
  return minute();
}

/** "active now", "active 5m ago", "active 3h ago", "active 2d ago", else "active <date>". */
export function activeAgo(at: number, now: number): string {
  const when = ago(at, now);
  return when === "just now" ? "active now" : `active ${when}`;
}

/** The absolute time, for a title attribute. */
export function absoluteTime(at: number): string {
  return new Date(at).toLocaleString();
}
