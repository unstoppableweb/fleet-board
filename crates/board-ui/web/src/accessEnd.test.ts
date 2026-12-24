import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ACCESS_END_NOTICE, reloadOnAccessEnd, setAccessEndView, setHostedRpc, showAccessEndAfterHello } from "./accessEnd";
import type { Rpc } from "./api/types";

const clientRpc = (): Rpc => async () => { throw new Error("Unexpected RPC"); };

describe("reload after access ends", () => {
  const reload = vi.fn();
  const closePage = vi.fn();
  const writeMark = vi.fn();
  const rpc = clientRpc();
  let browser: EventTarget;
  beforeEach(() => {
    reload.mockClear();
    closePage.mockClear();
    writeMark.mockReset();
    browser = new EventTarget();
    vi.stubGlobal("location", { reload, origin: "https://example.test", pathname: "/" });
    const history = { state: null as unknown, replaceState(state: unknown) { this.state = state; } };
    vi.stubGlobal("history", history);
    vi.stubGlobal("sessionStorage", {});
    vi.stubGlobal("localStorage", { setItem: writeMark });
    vi.stubGlobal("addEventListener", browser.addEventListener.bind(browser));
    vi.stubGlobal("removeEventListener", browser.removeEventListener.bind(browser));
    setAccessEndView(() => closePage(ACCESS_END_NOTICE));
    setHostedRpc(rpc);
    vi.useFakeTimers();
    vi.setSystemTime(100_000);
  });

  afterEach(() => {
    setHostedRpc();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("keeps the page when a previous session receives a refusal", () => {
    setHostedRpc(clientRpc());
    reloadOnAccessEnd(rpc);
    expect(closePage).not.toHaveBeenCalled();
    expect(reload).not.toHaveBeenCalled();
    expect(sessionStorage).toEqual({});
    setHostedRpc(rpc);
    reloadOnAccessEnd(rpc);
    expect(reload).toHaveBeenCalledOnce();
  });

  it("clears the page when the history update fails", () => {
    vi.spyOn(history, "replaceState").mockImplementation(() => { throw new Error("History unavailable"); });
    expect(() => reloadOnAccessEnd(rpc)).not.toThrow();
    expect(closePage).toHaveBeenCalledOnce();
    expect(reload).not.toHaveBeenCalled();
  });

  it("writes a time for hosted self-removal and reloads if storage rejects the write", () => {
    writeMark.mockImplementation(() => { throw new Error("Storage unavailable"); });
    reloadOnAccessEnd(rpc, true);
    expect(writeMark).toHaveBeenCalledExactlyOnceWith("boardAccessEnd", "100000");
    expect(reload).toHaveBeenCalledOnce();
  });

  it("acts on the mark one time in hosted mode and sends no mark in reply", () => {
    const mark = Object.assign(new Event("storage"), { key: "boardAccessEnd", newValue: "100000", storageArea: localStorage });
    setHostedRpc(false);
    browser.dispatchEvent(mark);
    reloadOnAccessEnd(rpc, true);
    expect(reload).not.toHaveBeenCalled();
    setHostedRpc(rpc);
    browser.dispatchEvent(mark);
    browser.dispatchEvent(mark);
    expect(reload).toHaveBeenCalledOnce();
    expect(writeMark).not.toHaveBeenCalled();
  });

  it("shows the notice and prevents a second reload for one minute", () => {
    reloadOnAccessEnd(rpc);
    expect(showAccessEndAfterHello(true)).toBe(true);
    expect(showAccessEndAfterHello(true)).toBe(false);
    vi.setSystemTime(159_999);
    reloadOnAccessEnd(rpc);
    expect(reload).toHaveBeenCalledOnce();
    expect(closePage).toHaveBeenCalledTimes(3);
    expect(closePage).toHaveBeenLastCalledWith("A board is no longer available to you. Reload the page to continue.");
    vi.setSystemTime(160_000);
    reloadOnAccessEnd(rpc);
    expect(reload).toHaveBeenCalledTimes(2);
  });
});
