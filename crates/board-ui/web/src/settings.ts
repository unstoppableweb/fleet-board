// Per-viewer UI preferences, kept in this browser's localStorage. Storage
// may be unavailable (private windows, blocked site data): every access is
// wrapped, and the defaults apply when it fails.

const KEY = "board.settings";

export interface Settings {
  /** Ask for an optional message when a card is dropped in another column (default off). */
  dropMessage: boolean;
  /** Hide the done sub-tasks in a task's Sub-tasks block (default off). */
  hideDoneSubtasks: boolean;
}

export const DEFAULT_SETTINGS: Settings = { dropMessage: false, hideDoneSubtasks: false };

export function readPreference(key: string): Record<string, unknown> {
  try {
    return JSON.parse(localStorage.getItem(key) ?? "{}") ?? {};
  } catch {
    return {};
  }
}

export function writePreference(key: string, value: object): boolean {
  try {
    localStorage.setItem(key, JSON.stringify(value));
    return true;
  } catch {
    return false;
  }
}

export function readSettings(): Settings {
  const record = readPreference(KEY);
  return { dropMessage: record.dropMessage === true, hideDoneSubtasks: record.hideDoneSubtasks === true };
}

/**
 * Saves the keys a caller owns over what is stored (read again now), so one surface's write never
 * puts back another's older value; returns false when storage is unavailable (the choice then lasts
 * for this tab only).
 */
export function writeSettings(patch: Partial<Settings>): boolean {
  const { dropMessage, hideDoneSubtasks } = { ...readSettings(), ...patch };
  return writePreference(KEY, { dropMessage, hideDoneSubtasks });
}

let localDrop: boolean | undefined;

export function askForDropMessage(): boolean {
  return localDrop ?? readSettings().dropMessage;
}

export function setDropMessage(dropMessage: boolean): void {
  localDrop = writeSettings({ dropMessage }) ? undefined : dropMessage;
}
