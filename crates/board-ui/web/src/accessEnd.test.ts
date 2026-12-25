import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ACCESS_END_NOTICE, reloadOnAccessEnd, setAccessEndView, setHostedRpc, showAccessEndAfterHello } from "./accessEnd";
import type { Rpc } from "./api/types";

const clientRpc = (): Rpc => async () => { throw new Error("Unexpected RPC"); };

describe("reload after access ends", () => {
  const reload = vi.fn();
  const closePage = vi.fn();
  const rpc = clientRpc();
  beforeEach(() => {
    reload.mockClear();
    closePage.mockClear();
    vi.stubGlobal("location", { reload, origin: "https://example.test", pathname: "/" });
    vi.stubGlobal("history", { state: { i: 7 }, replaceState: vi.fn() });
    vi.stubGlobal("sessionStorage", { removeItem(key: string) { Reflect.deleteProperty(this, key); } });
    setAccessEndView(() => closePage(ACCESS_END_NOTICE));
    setHostedRpc(rpc);
    vi.useFakeTimers();
    vi.setSystemTime(100_000);
  });

  afterEach(() => {
    setHostedRpc();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("keeps the page when a previous session receives a refusal", () => {
    setHostedRpc(clientRpc());
    reloadOnAccessEnd(rpc);
    expect(closePage).not.toHaveBeenCalled();
    expect(reload).not.toHaveBeenCalled();
    expect(sessionStorage.boardAccessEnd).toBeUndefined();
    expect(sessionStorage.boardAccessEndPending).toBeUndefined();
    setHostedRpc(rpc);
    reloadOnAccessEnd(rpc);
    expect(reload).toHaveBeenCalledOnce();
  });

  it("clears the page before writing the reload mark", () => {
    const write = vi.fn(() => { throw new Error("Storage unavailable"); });
    Object.defineProperty(sessionStorage, "boardAccessEndPending", { set: write });
    expect(() => reloadOnAccessEnd(rpc)).not.toThrow();
    expect(closePage).toHaveBeenCalledOnce();
    expect(closePage.mock.invocationCallOrder[0]).toBeLessThan(write.mock.invocationCallOrder[0]!);
    expect(reload).not.toHaveBeenCalled();
  });

  it("clears the pending notice at signed-out startup", () => {
    reloadOnAccessEnd(rpc);
    expect(showAccessEndAfterHello(false)).toBe(false);
    expect(showAccessEndAfterHello(true)).toBe(false);
    expect(closePage).toHaveBeenCalledOnce();
    expect(sessionStorage.boardAccessEnd).toBe("100000");
  });

  it("shows the notice and prevents a second reload for one minute", () => {
    reloadOnAccessEnd(rpc);
    expect(showAccessEndAfterHello(true)).toBe(true);
    expect(showAccessEndAfterHello(true)).toBe(false);
    expect(sessionStorage.boardAccessEnd).toBe("100000");
    expect(history.replaceState).not.toHaveBeenCalled();
    expect(history.state).toEqual({ i: 7 });
    vi.setSystemTime(159_999);
    reloadOnAccessEnd(rpc);
    expect(reload).toHaveBeenCalledOnce();
    expect(closePage).toHaveBeenCalledTimes(3);
    expect(closePage).toHaveBeenLastCalledWith("A board is no longer available to you. Reload the page to continue.");
    vi.setSystemTime(160_000);
    reloadOnAccessEnd(rpc);
    expect(reload).toHaveBeenCalledTimes(2);
  });

  it("clears the page before the delayed reload and limits it to one per minute", () => {
    setHostedRpc(rpc, true);
    vi.spyOn(Math, "random").mockReturnValue(0.75);
    reloadOnAccessEnd(rpc);
    expect(closePage).toHaveBeenCalledWith(ACCESS_END_NOTICE);
    expect(sessionStorage.boardAccessEnd).toBe("100000");
    expect(sessionStorage.boardAccessEndPending).toBe("1");
    vi.advanceTimersByTime(2_249);
    expect(reload).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(reload).toHaveBeenCalledTimes(1);
    expect(showAccessEndAfterHello(true)).toBe(true);

    vi.setSystemTime(159_999);
    reloadOnAccessEnd(rpc);
    expect(closePage).toHaveBeenCalledTimes(3);
    expect(closePage).toHaveBeenLastCalledWith(ACCESS_END_NOTICE);
    expect(sessionStorage.boardAccessEndPending).toBeUndefined();
    vi.advanceTimersByTime(3_000);
    expect(reload).toHaveBeenCalledTimes(1);
  });
});
