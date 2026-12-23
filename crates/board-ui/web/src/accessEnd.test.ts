import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ACCESS_END_NOTICE, reloadOnAccessEnd, setAccessEndView, showAccessEndAfterHello } from "./accessEnd";

describe("reload after access ends", () => {
  const reload = vi.fn();
  const closePage = vi.fn();
  beforeEach(() => {
    reload.mockClear();
    closePage.mockClear();
    setAccessEndView(() => closePage(ACCESS_END_NOTICE));
    vi.stubGlobal("location", { reload, origin: "https://example.test", pathname: "/" });
    const history = { state: null as unknown, replaceState(state: unknown) { this.state = state; } };
    vi.stubGlobal("history", history);
    vi.stubGlobal("sessionStorage", {});
    vi.useFakeTimers();
    vi.setSystemTime(100_000);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("reloads only when the server confirms the end of access", () => {
    reloadOnAccessEnd(false);
    expect(reload).not.toHaveBeenCalled();
    expect(sessionStorage).toEqual({});
    reloadOnAccessEnd(true);
    expect(reload).toHaveBeenCalledOnce();
  });

  it("shows the notice and prevents a second reload for one minute", () => {
    reloadOnAccessEnd(true);
    expect(showAccessEndAfterHello(true)).toBe(true);
    expect(showAccessEndAfterHello(true)).toBe(false);
    vi.setSystemTime(159_999);
    reloadOnAccessEnd(true);
    expect(reload).toHaveBeenCalledOnce();
    expect(closePage).toHaveBeenCalledTimes(3);
    expect(closePage).toHaveBeenLastCalledWith("A board is no longer available to you. Reload the page to continue.");
    vi.setSystemTime(160_000);
    reloadOnAccessEnd(true);
    expect(reload).toHaveBeenCalledTimes(2);
  });
});
