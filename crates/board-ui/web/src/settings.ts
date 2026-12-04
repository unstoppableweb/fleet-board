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

function storage(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

export function readSettings(): Settings {
  try {
    const raw = storage()?.getItem(KEY);
    if (!raw) return { ...DEFAULT_SETTINGS };
    const parsed: unknown = JSON.parse(raw);
    const record = typeof parsed === "object" && parsed !== null ? (parsed as Record<string, unknown>) : {};
    return { dropMessage: record.dropMessage === true, hideDoneSubtasks: record.hideDoneSubtasks === true };
  } catch {
    return { ...DEFAULT_SETTINGS };
  }
}

/**
 * Saves the keys a caller owns over what is stored (read again now), so one surface's write never
 * puts back another's older value; returns false when storage is unavailable (the choice then lasts
 * for this tab only).
 */
export function writeSettings(patch: Partial<Settings>): boolean {
  try {
    const store = storage();
    if (!store) return false;
    const settings = { ...readSettings(), ...patch };
    store.setItem(KEY, JSON.stringify({ dropMessage: settings.dropMessage, hideDoneSubtasks: settings.hideDoneSubtasks }));
    return true;
  } catch {
    return false;
  }
}

interface BoardViewSettings {
  list?: boolean;
  closed?: string[];
}

export function readBoardView(id: string): BoardViewSettings {
  try {
    return JSON.parse(storage()?.getItem(`board.view.${id}`) ?? "{}") ?? {};
  } catch {
    return {};
  }
}

export function writeBoardView(id: string, patch: BoardViewSettings): void {
  try {
    storage()?.setItem(`board.view.${id}`, JSON.stringify({ ...readBoardView(id), ...patch }));
  } catch {
    return;
  }
}
