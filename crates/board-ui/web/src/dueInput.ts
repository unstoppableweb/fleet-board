// Natural input for a due date, in the due picker's chunk: what a
// person types becomes a `YYYY-MM-DD` date, relative to their local today.
// It reads `YYYY-MM-DD`, `today`, `tomorrow`, `+3d`, `+2w`, `in 3 days`,
// `in 2 weeks`, a weekday (`fri`, `next friday`: the next one, never today),
// and a month and day (`dec 3`, `3 december`: the next such date from today).
import { dueDays, dueFromDays } from "./due";

const WEEKDAYS = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
const MONTHS = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];

/** A name from `names` that the word starts (3 letters at least), as its index. */
function nameIndex(names: readonly string[], word: string): number | undefined {
  if (word.length < 3) return undefined;
  const at = names.findIndex((name) => name.startsWith(word));
  return at < 0 ? undefined : at;
}

/** The day of the week of a day count: 0 is Monday (1970-01-01 was a Thursday). */
function weekday(days: number): number {
  return (((days + 3) % 7) + 7) % 7;
}

/** The date that `text` names, relative to `today`; undefined when it names none. */
export function parseDueInput(text: string, today: string): string | undefined {
  const now = dueDays(today);
  if (now === undefined) return undefined;
  const input = text.trim().toLowerCase().replace(/\s+/g, " ");
  if (input === "") return undefined;
  const at = (days: number): string | undefined => {
    const date = dueFromDays(days);
    return dueDays(date) === undefined ? undefined : date;
  };
  if (/^\d{4}-\d{2}-\d{2}$/.test(input)) return dueDays(input) === undefined ? undefined : input;
  if (input === "today" || input === "tod") return at(now);
  if (input === "tomorrow" || input === "tmr" || input === "tom") return at(now + 1);
  const relative = /^(?:\+|in )(\d{1,4}) ?(d|day|days|w|wk|wks|week|weeks)$/.exec(input);
  if (relative) return at(now + Number(relative[1]) * ((relative[2] ?? "d").startsWith("w") ? 7 : 1));
  const day = nameIndex(WEEKDAYS, input.replace(/^next /, ""));
  if (day !== undefined) {
    const ahead = (day - weekday(now) + 7) % 7;
    return at(now + (ahead === 0 ? 7 : ahead));
  }
  // "dec 3" or "3 dec": the next such date from today. Feb 29 can be up to 8
  // years away (2096, then 2104: 2100 is not a leap year); Feb 30 is never a date.
  const named = /^([a-z]+) (\d{1,2})$/.exec(input);
  const numbered = /^(\d{1,2}) ([a-z]+)$/.exec(input);
  const word = named?.[1] ?? numbered?.[2];
  const number = named?.[2] ?? numbered?.[1];
  const month = word === undefined ? undefined : nameIndex(MONTHS, word);
  if (month !== undefined && number !== undefined) {
    const year = Number(today.slice(0, 4));
    for (let y = year; y <= Math.min(year + 8, 9999); y += 1) {
      const date = `${y}-${String(month + 1).padStart(2, "0")}-${number.padStart(2, "0")}`;
      const days = dueDays(date);
      if (days !== undefined && days >= now) return date;
    }
  }
  return undefined;
}
