// Test-only: counts the characters that regular-expression runs and string
// scans examine while `run` runs, so a linearity test can assert how that
// count grows with the input (the way `workMeter.ts` does for loop steps),
// where wall-clock time is not deterministic. It wraps the built-in methods
// for the one call and puts them back after it; no app module imports it, so
// it costs the bundle nothing. A match counts what it consumed; a failed
// anchored or sticky pattern counts nothing; a failed unanchored search counts
// the rest of the text. A string copy counts nothing; the scan that reads the
// copy does.

type Method = (...args: unknown[]) => unknown;
/** Reads a call's arguments before it runs and gives its size once it has run. */
type Sizer = (self: unknown, args: unknown[]) => (result: unknown) => number;

let counting = false;

const searchedFrom = (text: string, position: unknown): number => (typeof position === "number" && position > 0 ? Math.min(position, text.length) : 0);
const indexOf = String.prototype.indexOf;

/** The characters `run` examines through regular expressions and string searches. */
export function countScans(run: () => void): number {
  if (counting) throw new Error("countScans does not nest");
  counting = true;
  let total = 0;
  const restore: Array<() => void> = [];
  const wrap = (proto: object, name: string, sizer: Sizer): void => {
    const table = proto as Record<string, Method>;
    const original = table[name]!;
    table[name] = function (this: unknown, ...args: unknown[]): unknown {
      const size = sizer(this, args);
      const result = original.apply(this, args);
      total += size(result);
      return result;
    };
    restore.push(() => {
      table[name] = original;
    });
  };
  const whole: Sizer = (self, args) => {
    const length = typeof args[0] === "string" ? String(self).length : 0;
    return () => length;
  };
  try {
    // Every regular-expression match goes through `exec` (test, match, matchAll, replace, search and split call it).
    wrap(RegExp.prototype, "exec", (self, args) => {
      const re = self as RegExp;
      const text = String(args[0]);
      const start = re.global || re.sticky ? Math.min(re.lastIndex, text.length) : 0;
      const anchored = re.sticky || re.source.startsWith("^");
      return (result) => {
        const found = result as RegExpExecArray | null;
        if (found === null) return anchored ? 0 : Math.max(0, text.length - start);
        return Math.max(0, found.index + found[0].length - start);
      };
    });
    // A search examines the text from its start to where it stopped.
    wrap(String.prototype, "indexOf", (self, args) => {
      const text = String(self);
      const start = searchedFrom(text, args[1]);
      const needle = String(args[0]).length;
      return (result) => Math.max(0, ((result as number) < 0 ? text.length : (result as number) + needle) - start);
    });
    wrap(String.prototype, "includes", (self, args) => {
      const text = String(self);
      const start = searchedFrom(text, args[1]);
      const needle = String(args[0]);
      const at = indexOf.call(text, needle, start);
      return () => Math.max(0, (at < 0 ? text.length : at + needle.length) - start);
    });
    // A split or replaceAll with a string pattern reads the whole text and does not call `exec`.
    for (const name of ["split", "replaceAll"]) wrap(String.prototype, name, whole);
    run();
    return total;
  } finally {
    for (const undo of restore.reverse()) undo();
    counting = false;
  }
}
