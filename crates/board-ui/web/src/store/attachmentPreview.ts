/** How much of a text attachment the preview reads first; the stream is cancelled there. */
export const TEXT_PREVIEW_MAX = 256 * 1024;

/** The largest text file "Show all" reads whole; past it, the preview offers the download. */
export const SHOW_ALL_MAX = 2 * 1024 * 1024;

/** The largest pretty-printed JSON the preview builds; past it, the file shows as it is. */
export const PRETTY_JSON_MAX = 1024 * 1024;
/** The deepest nesting the preview pretty-prints. */
export const PRETTY_JSON_DEPTH = 64;

/** Whether JSON `text` nests deeper than PRETTY_JSON_DEPTH: one pass, before anything is parsed. */
function tooDeep(text: string): boolean {
  let depth = 0;
  let inString = false;
  for (let i = 0; i < text.length; i += 1) {
    const c = text[i];
    if (inString) {
      if (c === "\\") i += 1;
      else if (c === '"') inString = false;
    } else if (c === '"') inString = true;
    else if (c === "[" || c === "{") {
      depth += 1;
      if (depth > PRETTY_JSON_DEPTH) return true;
    } else if (c === "]" || c === "}") depth -= 1;
  }
  return false;
}

/** Thrown by `prettyBounded` when the output would pass PRETTY_JSON_MAX or the nesting PRETTY_JSON_DEPTH. */
const TOO_BIG = Symbol("too big");

/** How much of one string is escaped at a time, so no step builds more than a few times this. */
const STRING_CHUNK = 4096;

/**
 * `JSON.stringify(value, null, 2)` for a value from `JSON.parse`, counting
 * the output as it is built and stopping (null) as soon as it would pass
 * PRETTY_JSON_MAX characters: the expansion is never built, even for values
 * that print longer than they are written (`1e20`, escapes, indentation).
 */
function prettyBounded(value: unknown): string | null {
  const parts: string[] = [];
  let size = 0;
  const push = (part: string): void => {
    size += part.length;
    if (size > PRETTY_JSON_MAX) throw TOO_BIG;
    parts.push(part);
  };
  const pushString = (text: string): void => {
    // Every character prints as at least one: stop before escaping what cannot fit.
    if (size + text.length + 2 > PRETTY_JSON_MAX) throw TOO_BIG;
    push('"');
    for (let i = 0; i < text.length; ) {
      let end = Math.min(i + STRING_CHUNK, text.length);
      // Never split a surrogate pair (each half alone would print escaped).
      const last = text.charCodeAt(end - 1);
      if (end < text.length && last >= 0xd800 && last <= 0xdbff) end -= 1;
      push(JSON.stringify(text.slice(i, end)).slice(1, -1));
      i = end;
    }
    push('"');
  };
  const walk = (v: unknown, indent: string, depth: number): void => {
    if (v === null || typeof v === "boolean" || typeof v === "number") {
      push(JSON.stringify(v));
      return;
    }
    if (typeof v === "string") {
      pushString(v);
      return;
    }
    if (depth >= PRETTY_JSON_DEPTH) throw TOO_BIG;
    const inner = `${indent}  `;
    if (Array.isArray(v)) {
      if (v.length === 0) return push("[]");
      push("[");
      v.forEach((item: unknown, i) => {
        push(i === 0 ? `\n${inner}` : `,\n${inner}`);
        walk(item, inner, depth + 1);
      });
      push(`\n${indent}]`);
      return;
    }
    const record = v as Record<string, unknown>;
    const keys = Object.keys(record);
    if (keys.length === 0) return push("{}");
    push("{");
    keys.forEach((key, i) => {
      push(i === 0 ? `\n${inner}` : `,\n${inner}`);
      pushString(key);
      push(": ");
      walk(record[key], inner, depth + 1);
    });
    push(`\n${indent}}`);
  };
  try {
    walk(value, "", 0);
  } catch (error) {
    if (error === TOO_BIG) return null;
    throw error;
  }
  return parts.join("");
}

/**
 * JSON text as the preview shows it: pretty-printed with two spaces when the
 * whole file parses and the result stays within PRETTY_JSON_MAX characters
 * and PRETTY_JSON_DEPTH levels, else as it is (a cut-off head, not JSON
 * after all, or a file built to expand). The bound holds while printing.
 */
export function prettyJson(text: string, whole: boolean): string {
  if (!whole || text.length > PRETTY_JSON_MAX || tooDeep(text)) return text;
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return text;
  }
  return prettyBounded(value) ?? text;
}

/** The previous or next attachment in a group (a comment's, or the item's own), wrapping around; null alone. */
export function stepAttachment<T extends { id: string }>(group: readonly T[], id: string, delta: 1 | -1): T | null {
  if (group.length < 2) return null;
  const at = group.findIndex((a) => a.id === id);
  if (at < 0) return null;
  return group[(at + delta + group.length) % group.length] ?? null;
}
