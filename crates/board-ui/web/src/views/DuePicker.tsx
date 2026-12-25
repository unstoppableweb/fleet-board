// The due date picker, a lazy chunk: a text field
// that reads natural input ("fri", "in 2w", "dec 3") and a month grid. In the
// grid the arrows move one day or one week, Page Up and Page Down one month,
// Home and End to the week's start and end, and Enter or Space picks. Esc
// closes it (the popover). Linear's picker works the same way. The popover
// comes with this chunk (`DuePopover`), so a task open loads no overlay code.
import { createEffect, createMemo, createSignal, For, on, onMount, Show, type JSX } from "solid-js";
import { dueDays, dueFromDays, dueLabel } from "../due";
import { Popover } from "../ui/Popover";
import { parseDueInput } from "../dueInput";
import "../styles/due-picker.css";

export interface DuePickerProps {
  /** The current due date, or undefined. */
  value: string | undefined;
  /** The reader's local today, `YYYY-MM-DD`. */
  today: string;
  /** "Due date" or "Target date". */
  noun: string;
  /** A picked date, or null to clear. */
  onPick: (due: string | null) => void;
  waiting?: boolean;
  notice?: string;
}

const WEEK = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
const MONTH_NAMES = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

const weekday = (days: number): number => (((days + 3) % 7) + 7) % 7;

/** The same day in the month `delta` months away, clamped to that month's length. */
function addMonths(date: string, delta: number): string {
  const year0 = Number(date.slice(0, 4));
  const month0 = Number(date.slice(5, 7));
  const d = Number(date.slice(8, 10));
  const index = year0 * 12 + (month0 - 1) + delta;
  const year = Math.floor(index / 12);
  const month = (index % 12) + 1;
  const last = new Date(Date.UTC(year, month, 0)).getUTCDate();
  return `${year}-${String(month).padStart(2, "0")}-${String(Math.min(d, last)).padStart(2, "0")}`;
}

export default function DuePicker(props: DuePickerProps): JSX.Element {
  const start = (value = props.value): string => value !== undefined && dueDays(value) !== undefined ? value : props.today;
  const [focused, setFocused] = createSignal(start());
  const [text, setText] = createSignal("");
  const parsed = createMemo(() => parseDueInput(text(), props.today));
  let field: HTMLInputElement | undefined;
  let grid: HTMLDivElement | undefined;
  onMount(() => field?.focus());

  /** The shown month, `YYYY-MM`. A memo, so a move within the month keeps the grid's rows (and the day under a click). */
  const month = createMemo(() => focused().slice(0, 7));
  /** The grid's weeks: Monday first, from the week of the 1st to the week of the last day. */
  const weeks = createMemo(() => {
    const first = `${month()}-01`;
    const start = dueDays(first) ?? 0;
    const from = start - weekday(start);
    // The month's length from the calendar, so December 9999 has its days too.
    const length = new Date(Date.UTC(Number(first.slice(0, 4)), Number(first.slice(5, 7)), 0)).getUTCDate();
    const rows: string[][] = [];
    for (let day = from; day < start + length; day += 7) rows.push(Array.from({ length: 7 }, (_, i) => dueFromDays(day + i)));
    return rows;
  });
  /** A day the daemon stores (1970-01-01 to 9999-12-31); a spill-over day outside it is shown but not picked. */
  const storable = (date: string): boolean => dueDays(date) !== undefined;
  const title = (): string => `${MONTH_NAMES[Number(focused().slice(5, 7)) - 1]} ${focused().slice(0, 4)}`;
  const move = (to: string | undefined): void => {
    if (to === undefined || dueDays(to) === undefined) return;
    setFocused(to);
    queueMicrotask(() => grid?.querySelector<HTMLElement>(`[data-date="${to}"]`)?.focus());
  };
  createEffect(on(() => props.value, () => {
    if (grid?.contains(document.activeElement)) move(start());
    else setFocused(start());
  }, { defer: true }));
  /** The day of an event's target, if it is a day of the grid. */
  const dayOf = (target: EventTarget | null): string | undefined =>
    target instanceof HTMLElement ? (target.closest("[data-date]")?.getAttribute("data-date") ?? undefined) : undefined;
  const pick = (date: string | null): void => {
    if (!props.waiting) props.onPick(date);
  };
  const onGridKey = (e: KeyboardEvent): void => {
    if (props.waiting) return;
    // The keys move from the day that has focus (a spill-over day too), else the picker's day.
    const from = dayOf(e.target) ?? focused();
    const at = dueDays(from) ?? 0;
    const shift = (days: number): string => dueFromDays(at + days);
    const keys: Record<string, () => string | undefined> = {
      ArrowLeft: () => shift(-1),
      ArrowRight: () => shift(1),
      ArrowUp: () => shift(-7),
      ArrowDown: () => shift(7),
      PageUp: () => addMonths(from, -1),
      PageDown: () => addMonths(from, 1),
      Home: () => shift(-weekday(at)),
      End: () => shift(6 - weekday(at)),
    };
    const to = keys[e.key];
    if (to !== undefined) {
      e.preventDefault();
      move(to());
    } else if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      const date = dayOf(e.target);
      if (date !== undefined && storable(date)) pick(date);
    }
  };
  /**
   * Tab and Shift+Tab go round the picker's tab stops only: the field, the
   * month buttons, the picker's day (the grid's one tab stop) and Clear. The
   * popover's own wrap would count every enabled day.
   */
  const onTab = (e: KeyboardEvent): void => {
    if (e.key !== "Tab" || !(e.currentTarget instanceof HTMLElement)) return;
    const stops = [...e.currentTarget.querySelectorAll<HTMLElement>("input, button:not([disabled])")].filter((el) => el.tabIndex >= 0);
    const here = dayOf(e.target) !== undefined ? stops.findIndex((el) => el.hasAttribute("data-date")) : stops.indexOf(e.target as HTMLElement);
    const next = stops[(here + (e.shiftKey ? stops.length - 1 : 1)) % stops.length];
    if (here < 0 || next === undefined) return;
    e.preventDefault();
    next.focus();
  };
  /** A month button: at the range's end it becomes disabled, so the focus moves to the picker's day first. */
  const nav = (delta: number): void => {
    if (props.waiting) return;
    const to = addMonths(focused(), delta);
    if (to.slice(0, 7) <= "1970-01" || to.slice(0, 7) >= "9999-12") move(to);
    else setFocused(to);
  };
  const long = (date: string): string => {
    const days = dueDays(date) ?? 0;
    const names = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    return `${names[weekday(days)]}, ${dueLabel(date, "0000")}`;
  };

  return (
    <div class="due-picker" data-testid="due-picker" onKeyDown={onTab}>
      <input
        ref={field}
        class="due-picker-field"
        type="text"
        aria-label={`${props.noun}: type a date`}
        readOnly={props.waiting}
        placeholder="Type a date: fri, in 2w, dec 3"
        data-testid="due-input"
        value={text()}
        onInput={(e) => setText(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (props.waiting) return;
          if (e.key === "Enter") {
            e.preventDefault();
            const date = parsed();
            if (date !== undefined) pick(date);
          } else if (e.key === "ArrowDown") {
            e.preventDefault();
            move(focused());
          }
        }}
      />
      <p class="due-picker-hint" aria-live="polite" data-testid="due-input-result">
        <Show when={text().trim() !== ""}>{parsed() !== undefined ? long(parsed() ?? "") : "Not a date"}</Show>
      </p>
      <div class="due-picker-head">
        <button type="button" class="due-picker-nav" aria-label="Previous month" disabled={month() <= "1970-01"} aria-disabled={props.waiting || undefined} onClick={() => nav(-1)}>
          ‹
        </button>
        <span class="due-picker-title" aria-live="polite">
          {title()}
        </span>
        <button type="button" class="due-picker-nav" aria-label="Next month" disabled={month() >= "9999-12"} aria-disabled={props.waiting || undefined} onClick={() => nav(1)}>
          ›
        </button>
      </div>
      <div
        ref={grid}
        role="grid"
        aria-label={title()}
        class="due-picker-grid"
        data-testid="due-grid"
        onKeyDown={onGridKey}
        onFocusIn={(e) => {
          // Keep the picker's day in step with real focus (Tab and Shift+Tab move it too).
          // A spill-over day of another month keeps the shown month (no jump); Enter
          // still picks the day that has focus.
          const date = e.target instanceof HTMLElement ? e.target.getAttribute("data-date") : null;
          if (date !== null && storable(date) && date.slice(0, 7) === month()) setFocused(date);
        }}
      >
        <div role="row" class="due-picker-week">
          <For each={WEEK}>
            {(name) => (
              <span role="columnheader" class="due-picker-weekday">
                {name}
              </span>
            )}
          </For>
        </div>
        <For each={weeks()}>
          {(week) => (
            <div role="row" class="due-picker-week">
              <For each={week}>
                {(date) => (
                  <span role="gridcell" aria-selected={date === props.value}>
                    {/* A spill-over day outside 1970-01-01 to 9999-12-31 is an empty cell. */}
                    <Show when={storable(date)}>
                      <button
                        type="button"
                        class="due-picker-day"
                        classList={{ outside: date.slice(0, 7) !== month(), today: date === props.today, picked: date === props.value }}
                        tabIndex={date === focused() ? 0 : -1}
                        aria-label={long(date)}
                        aria-current={date === props.today ? "date" : undefined}
                        data-date={date}
                        aria-disabled={props.waiting || undefined}
                        onClick={() => pick(date)}
                      >
                        {Number(date.slice(8, 10))}
                      </button>
                    </Show>
                  </span>
                )}
              </For>
            </div>
          )}
        </For>
      </div>
      <Show when={props.value !== undefined}>
        <button type="button" class="due-picker-clear" data-testid="due-clear" aria-disabled={props.waiting || undefined} onClick={() => pick(null)}>
          Clear {props.noun.toLowerCase()}
        </button>
      </Show>
      <p class="due-picker-notice muted" role="status">{props.waiting ? "Saving…" : props.notice}</p>
    </div>
  );
}

/** The picker in its popover beside `anchor`: the item panel renders it while the picker is open. */
export function DuePopover(props: DuePickerProps & { anchor: () => HTMLElement | undefined; onClose: () => void }): JSX.Element {
  return (
    <Popover open anchor={props.anchor} returnFocus={props.anchor} onClose={props.onClose} role="dialog" label={props.noun} testid="due-popover" dismissable={() => !props.waiting}>
      <DuePicker value={props.value} today={props.today} noun={props.noun} onPick={props.onPick} waiting={props.waiting} notice={props.notice} />
    </Popover>
  );
}
