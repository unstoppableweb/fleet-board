// The shortcut registry (DESIGN.md, "Keyboard"; docs/design/interaction.md):
// every keyboard shortcut is declared once, with a scope and a label, and
// dispatched by one document listener. Buttons, menus and tooltips read a
// shortcut's key from here to show it ("menus teach shortcuts"), and a
// future `?` sheet lists them (`listShortcuts`).
//
// Guard, following Linear: a shortcut without a modifier never fires while
// the user types (a field, a textarea, a contenteditable), inside a
// dialog or an open menu or list, on auto-repeat, during an input method's composition, or when a
// modifier is held; Esc leaves the field first. A shortcut with `Mod`
// (⌘ on Apple platforms, Ctrl elsewhere) fires while typing only when it
// says so (`whileTyping`).

import { isComposing } from "./layers";

/** Where a shortcut applies (interaction.md, "Keyboard"). */
export type ShortcutScope = "global" | "board" | "card" | "panel" | "menu";

export interface ShortcutSpec {
  /** Stable id (`item.create`). One registration per id at a time. */
  id: string;
  /** A key (`c`, `?`, `Enter`, ` ` for Space) or a chord with modifiers (`Mod+k`, `Alt+ArrowUp`, `Shift+ `). A shifted character is its own key: `?`, not `Shift+/`. */
  key: string;
  scope: ShortcutScope;
  /** What it does, in the board's words (New item). */
  label: string;
  /** Runs the shortcut; the event's default is prevented first. */
  run: (event: KeyboardEvent) => void;
  /** Whether the shortcut applies now (a dialog of the view open, say); default yes. */
  when?: () => boolean;
  /** A `Mod` chord that also fires while typing (a command palette); default no. */
  whileTyping?: boolean;
}

export interface ShortcutInfo {
  id: string;
  key: string;
  scope: ShortcutScope;
  label: string;
}

const registry = new Map<string, ShortcutSpec>();
let listening = false;

/** Whether the platform's primary modifier is ⌘ (Apple) rather than Ctrl. */
export function isApple(): boolean {
  const platform = typeof navigator === "undefined" ? "" : navigator.platform || navigator.userAgent;
  return /Mac|iPhone|iPad|iPod/i.test(platform);
}

/** Whether a key event's target is somewhere the user types (shortcuts leave it alone). */
export function isTypingTarget(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false;
  if (target instanceof HTMLElement && target.isContentEditable) return true;
  return target.closest("input, textarea, select, [contenteditable]:not([contenteditable='false'])") !== null;
}

interface Chord {
  key: string;
  mod: boolean;
  shift: boolean;
  alt: boolean;
}

/** Parses `Mod+Shift+k` into its parts; the key is compared case-insensitively. */
export function parseChord(spec: string): Chord {
  const parts = spec.split("+");
  const key = parts.pop() ?? "";
  const mods = new Set(parts.map((part) => part.toLowerCase()));
  return { key: key === "" ? "+" : key.toLowerCase(), mod: mods.has("mod"), shift: mods.has("shift"), alt: mods.has("alt") };
}

/** Whether an event is this chord (exact modifiers; a shifted symbol like `?` matches with or without Shift). */
export function matches(event: KeyboardEvent, chord: Chord): boolean {
  const mod = isApple() ? event.metaKey : event.ctrlKey;
  const other = isApple() ? event.ctrlKey : event.metaKey;
  if (mod !== chord.mod || other || event.altKey !== chord.alt) return false;
  const key = event.key.toLowerCase();
  if (isApple() && chord.alt && !chord.mod && !chord.shift && chord.key === "f" && event.code === "KeyF") return !event.shiftKey;
  if (key !== chord.key) return false;
  // A symbol typed with Shift (`?`) is its own key; letters, digits, Space and named
  // keys (Enter, the arrows) keep the exact Shift state: Shift+Space is not Space.
  return /^[a-z0-9 ]$/.test(key) || key.length > 1 ? event.shiftKey === chord.shift : true;
}

/** The key as shown beside a label: `C`, `⌘K`, `Ctrl+K`, `↵`. */
export function keyLabel(spec: string): string {
  const chord = parseChord(spec);
  const apple = isApple();
  const names: Record<string, string> = { enter: "↵", escape: "Esc", arrowup: "↑", arrowdown: "↓", arrowleft: "←", arrowright: "→", " ": "Space" };
  const key = names[chord.key] ?? (chord.key.length === 1 ? chord.key.toUpperCase() : chord.key);
  return [chord.mod && (apple ? "⌘" : "Ctrl"), chord.alt && (apple ? "⌥" : "Alt"), chord.shift && (apple ? "⇧" : "Shift"), key].filter(Boolean).join(apple ? "" : "+");
}

const onKeyDown = (event: KeyboardEvent): void => {
  if (event.defaultPrevented || event.repeat || isComposing(event)) return;
  const typing = isTypingTarget(event.target);
  // A dialog, or an open menu or list (its keys are its own: a menu without type-to-filter
  // leaves printable keys alone, and `c` must not open "New task" behind it).
  const inDialog = (event.target instanceof Element && event.target.closest("[role=dialog], [role=alertdialog], [role=menu], [role=listbox]") !== null)
    || document.querySelector("[data-ui-layer] [role=menu], [data-ui-layer] [role=listbox]") !== null;
  for (const spec of registry.values()) {
    const chord = parseChord(spec.key);
    if (!matches(event, chord)) continue;
    if (document.querySelector(".nav-content[inert]")) return;
    // Single keys never fire while typing, in a dialog or in a menu; chords only when they say so.
    if (!chord.mod && (typing || inDialog)) continue;
    if (chord.mod && typing && spec.whileTyping !== true) continue;
    if (spec.when !== undefined && !spec.when()) continue;
    event.preventDefault();
    spec.run(event);
    return;
  }
};

/** Registers a shortcut; returns its unregister function (call it on cleanup). */
export function registerShortcut(spec: ShortcutSpec): () => void {
  registry.set(spec.id, spec);
  if (!listening && typeof document !== "undefined") {
    document.addEventListener("keydown", onKeyDown);
    listening = true;
  }
  return () => {
    if (registry.get(spec.id) === spec) registry.delete(spec.id);
  };
}

/** Everything registered now, for a `?` sheet. */
export function listShortcuts(): ShortcutInfo[] {
  return [...registry.values()].map(({ id, key, scope, label }) => ({ id, key, scope, label }));
}

/** A registered shortcut's key by id, or the spec itself when it is a key (`c`). */
export function shortcutKey(idOrKey: string): string {
  return registry.get(idOrKey)?.key ?? idOrKey;
}

/** Quick open (⌘K / Ctrl+K), also from a field: the board and unified views add when and run. */
export const QUICK_OPEN = { id: "search.open", key: "Mod+k", scope: "global", label: "Quick open", whileTyping: true } as const;
