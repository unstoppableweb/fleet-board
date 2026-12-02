// Free-form item fields (phase 08, manifest feature `item.fields`): the
// core's rules, client side (`board-core/src/field.rs`), so the panel can
// refuse a bad key or value before sending it. The daemon stays the
// authority: its `invalid_request` message is shown as it says.

/** Most fields on one item. */
export const MAX_ITEM_FIELDS = 32;
/** Longest value, in characters (Unicode scalar values, as the core counts). */
export const MAX_FIELD_VALUE_CHARS = 512;
/** Longest key, in bytes (keys are ASCII). */
export const MAX_FIELD_KEY_LEN = 64;

const KEY = /^[a-z0-9][a-z0-9._-]{0,63}$/;
const CONTROL = /\p{Cc}/u;

/** Why a key is refused, or null when it is valid. */
export function fieldKeyError(key: string): string | null {
  if (key === "") return "Enter a key.";
  return KEY.test(key) ? null : "Keys are lowercase letters, digits, '.', '_' and '-', starting with a letter or digit (at most 64).";
}

/** Why a value (as typed; it is trimmed) is refused, or null when it is valid. */
export function fieldValueError(value: string): string | null {
  const trimmed = value.trim();
  if (trimmed === "") return "Enter a value.";
  if (CONTROL.test(trimmed)) return "Values are a single line without control characters.";
  if ([...trimmed].length > MAX_FIELD_VALUE_CHARS) return `Values are at most ${MAX_FIELD_VALUE_CHARS} characters.`;
  return null;
}

/**
 * Why setting `key` on an item holding `fields` would be refused, or null:
 * a new key past `MAX_ITEM_FIELDS` is; overwriting an existing one never is.
 */
export function fieldCountError(fields: Readonly<Record<string, string>> | undefined, key: string): string | null {
  const held = fields ?? {};
  if (Object.hasOwn(held, key)) return null;
  return Object.keys(held).length >= MAX_ITEM_FIELDS ? `An item has at most ${MAX_ITEM_FIELDS} fields.` : null;
}

/** The first reason `key = value` cannot be set on an item holding `fields`, or null. */
export function fieldSetError(fields: Readonly<Record<string, string>> | undefined, key: string, value: string): string | null {
  return fieldKeyError(key) ?? fieldValueError(value) ?? fieldCountError(fields, key);
}

/** An item's fields as sorted `[key, value]` pairs (the daemon's order). */
export function fieldEntries(fields: Readonly<Record<string, string>> | undefined): Array<[string, string]> {
  return Object.entries(fields ?? {}).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
}
