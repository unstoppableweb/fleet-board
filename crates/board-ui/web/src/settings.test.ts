import { afterEach, describe, expect, it, vi } from "vitest";
import { DEFAULT_SETTINGS, readSettings, writeSettings } from "./settings";

function memoryStorage(): Storage {
  const data = new Map<string, string>();
  return {
    get length() { return data.size; },
    clear: () => data.clear(),
    getItem: (key) => data.get(key) ?? null,
    key: (index) => [...data.keys()][index] ?? null,
    removeItem: (key) => void data.delete(key),
    setItem: (key, value) => void data.set(key, String(value)),
  };
}

afterEach(() => vi.unstubAllGlobals());

describe("settings", () => {

  it("falls back to the defaults on garbage or unavailable storage", () => {
    const storage = memoryStorage();
    storage.setItem("board.settings", "{not json");
    vi.stubGlobal("localStorage", storage);
    expect(readSettings()).toEqual({ dropMessage: false, hideDoneSubtasks: false });
    storage.setItem("board.settings", JSON.stringify({ dropMessage: "yes" }));
    expect(readSettings()).toEqual({ dropMessage: false, hideDoneSubtasks: false });

    const throwing = memoryStorage();
    throwing.getItem = () => { throw new Error("SecurityError"); };
    throwing.setItem = () => { throw new Error("QuotaExceededError"); };
    vi.stubGlobal("localStorage", throwing);
    expect(readSettings()).toEqual({ dropMessage: false, hideDoneSubtasks: false });
    expect(writeSettings({ dropMessage: true, hideDoneSubtasks: false })).toBe(false);

    vi.stubGlobal("localStorage", undefined);
    expect(readSettings()).toEqual({ dropMessage: false, hideDoneSubtasks: false });
    expect(writeSettings({ dropMessage: true, hideDoneSubtasks: false })).toBe(false);
  });
});
