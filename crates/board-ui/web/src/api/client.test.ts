import { afterEach, describe, expect, it, vi } from "vitest";
import { ApiClient, forgetToken, isApiError, PROTOCOL, storedToken, stripToken, keepTokenIf } from "./client";
import * as client from "./client";
import { titleSearch } from "../search/providers";
import { WaitingFeed } from "../store/waiting";
import type { Agent } from "./types";

const human: Agent = {
  id: "agt_human",
  name: "ada",
  kind: "human",
  display_name: "Ada L.",
  state: "active",
  created_at: 1,
};

function respond(status: number, body: unknown): ReturnType<typeof vi.fn> {
  const fetch = vi.fn(async () => new Response(JSON.stringify(body), { status }));
  vi.stubGlobal("fetch", fetch);
  return fetch;
}

function errorBody(code: string): unknown {
  return { ok: false, error: { code, message: code, retryable: false } };
}

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("ApiClient", () => {
  it("speaks protocol 4 with the agent's bearer token", async () => {
    const fetch = respond(200, { ok: true, result: { items: [], cursor: "dbs_a.1.x" } });
    await new ApiClient("bat_secret").rpc("list_boards", {});
    const init = fetch.mock.calls[0]?.[1] as RequestInit;
    const headers = init.headers as Record<string, string>;
    expect(PROTOCOL).toBe("4");
    expect(headers["Board-Protocol"]).toBe("4");
    expect(headers.Authorization).toBe("Bearer bat_secret");
  });

  it("keeps the agent hello signed in as", async () => {
    respond(200, { protocol: 4, store_id: "dbs_a", agent: human, cursor: "dbs_a.1.x" });
    const client = new ApiClient("bat_secret");
    expect(client.agent).toBeNull();
    await client.hello();
    expect(client.agent).toEqual(human);
  });

  it("reports a 401 as unauthorized, without the forbidden hook", async () => {
    respond(401, errorBody("unauthorized"));
    const client = new ApiClient("bat_rotated");
    const calls: string[] = [];
    client.onUnauthorized = () => calls.push("unauthorized");
    client.onForbidden = () => calls.push("forbidden");
    const error = await client.rpc("list_boards", {}).catch((e: unknown) => e);
    expect(isApiError(error) && error.code).toBe("unauthorized");
    expect(calls).toEqual(["unauthorized"]);
  });

  it("reports a 403 as forbidden and keeps the session", async () => {
    respond(403, errorBody("forbidden"));
    const client = new ApiClient("bat_secret");
    const calls: string[] = [];
    client.onUnauthorized = () => calls.push("unauthorized");
    client.onForbidden = () => calls.push("forbidden");
    const error = await client.rpc("move_item", { item: "tsk_1", to: { status: "sts_1" } }).catch((e: unknown) => e);
    expect(isApiError(error) && error.code).toBe("forbidden");
    expect(isApiError(error) && error.status).toBe(403);
    expect(calls).toEqual(["forbidden"]);
  });

  it("keeps the session and the token on a pending credential change (a retryable 503)", async () => {
    respond(503, {
      ok: false,
      error: { code: "unavailable", message: "a credential change is in progress; send the request again", retryable: true },
    });
    const client = new ApiClient("bat_secret");
    const calls: string[] = [];
    client.onUnauthorized = () => calls.push("unauthorized");
    client.onForbidden = () => calls.push("forbidden");
    const error = await client.rpc("list_boards", {}).catch((e: unknown) => e);
    expect(isApiError(error) && error.code).toBe("unavailable");
    expect(isApiError(error) && error.retryable).toBe(true);
    expect(calls).toEqual([]);
  });
});

// Storage that throws (a SecurityError from
// getItem/setItem/removeItem, not only from the getter) never crashes the
// app: the token helpers fall back to "nothing stored".
describe("ApiClient busy retry", () => {
  const busy = { ok: false, error: { code: "unavailable", message: "busy", details: { reason: "query_busy" }, retryable: true } };
  const budget = { ok: false, error: { code: "unavailable", message: "over", details: { reason: "query_budget" }, retryable: true } };
  const page = { ok: true, result: { items: [{ name: "ada" }], cursor: "dbs_a.1.x" } };

  function answers(...bodies: unknown[]): ReturnType<typeof vi.fn> {
    const fetch = vi.fn(async () => {
      const body = bodies.length > 1 ? bodies.shift() : bodies[0];
      return new Response(JSON.stringify(body), { status: (body as { ok: boolean }).ok ? 200 : 503 });
    });
    vi.stubGlobal("fetch", fetch);
    return fetch;
  }

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("sends a busy member, agent list or agent read again, so the caller gets the page", async () => {
    vi.useFakeTimers();
    vi.spyOn(Math, "random").mockReturnValue(0);
    for (const method of ["list_members", "list_agents", "get_agent"] as const) {
      const fetch = answers(busy, busy, page);
      const params = method === "list_members" ? { board: "brd_a" } : method === "get_agent" ? { agent: "ada" } : {};
      const result = new ApiClient("bat_secret").rpc(method, params as never);
      await vi.advanceTimersByTimeAsync(2000);
      await expect(result).resolves.toEqual(page.result);
      expect(fetch).toHaveBeenCalledTimes(3);
    }
  });

  it("stops after three busy retries with a jittered, growing wait", async () => {
    vi.useFakeTimers();
    vi.spyOn(Math, "random").mockReturnValue(0);
    const fetch = answers(busy);
    const result = new ApiClient("bat_secret").rpc("list_members", { board: "brd_a" });
    const settled = expect(result).rejects.toMatchObject({ code: "unavailable" });
    // 50 % of 250, 1000 and 2500 ms with the lowest jitter.
    await vi.advanceTimersByTimeAsync(124);
    expect(fetch).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(fetch).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(500 + 1250);
    await settled;
    expect(fetch).toHaveBeenCalledTimes(4);
  });

  it("sends a budget stop again one time only", async () => {
    vi.useFakeTimers();
    vi.spyOn(Math, "random").mockReturnValue(0);
    const once = answers(budget, page);
    const result = new ApiClient("bat_secret").rpc("list_agents", {});
    await vi.advanceTimersByTimeAsync(500);
    await expect(result).resolves.toEqual(page.result);
    expect(once).toHaveBeenCalledTimes(2);
    const twice = answers(budget);
    const failed = new ApiClient("bat_secret").rpc("list_agents", {});
    const settled = expect(failed).rejects.toMatchObject({ details: { reason: "query_budget" } });
    await vi.advanceTimersByTimeAsync(2000);
    await settled;
    expect(twice).toHaveBeenCalledTimes(2);
  });

  it("does not send other methods or other errors again", async () => {
    const other = answers(busy);
    await expect(new ApiClient("bat_secret").rpc("list_boards", {})).rejects.toMatchObject({ code: "unavailable" });
    expect(other).toHaveBeenCalledTimes(1);
    const lost = answers({ ok: false, error: { code: "unavailable", message: "restarting", retryable: true } });
    await expect(new ApiClient("bat_secret").rpc("list_members", { board: "brd_a" })).rejects.toMatchObject({ code: "unavailable" });
    expect(lost).toHaveBeenCalledTimes(1);
  });

  it("an abort during the wait ends the read with no second request", async () => {
    const fetch = answers(busy, page);
    const controller = new AbortController();
    const result = new ApiClient("bat_secret").rpc("list_members", { board: "brd_a" }, controller.signal);
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(1));
    controller.abort();
    await expect(result).rejects.toBeDefined();
    expect(fetch).toHaveBeenCalledTimes(1);
  });
});

describe("token storage when every storage call throws", () => {
  it("reads nothing and writes nothing, without throwing", () => {
    const denied = (): never => {
      throw new DOMException("denied", "SecurityError");
    };
    vi.stubGlobal("localStorage", { getItem: denied, setItem: denied, removeItem: denied });
    expect(storedToken()).toBeNull();
    expect(() => keepTokenIf(null, "fake-value")).not.toThrow();
    expect(() => forgetToken("fake-value")).not.toThrow();
    vi.stubGlobal("localStorage", undefined);
    expect(storedToken()).toBeNull();
  });
});

// Every `token=` parameter leaves the
// address, in each spelling linkToken.ts recognises and any position, fragment and query; a link with
// more than one distinct token, a malformed escape, another spelling or a
// query token is invalid (nothing is picked). The values are fake.
describe("stripToken", () => {
  let href = "";
  const at = (url: string): void => {
    href = url;
    const parsed = new URL(url);
    vi.stubGlobal("location", {
      get href() { return href; },
      get origin() { return new URL(href).origin; },
      get pathname() { return new URL(href).pathname; },
      get search() { return new URL(href).search; },
      get hash() { return new URL(href).hash; },
    });
    // As a browser does: another origin is refused (a SecurityError).
    vi.stubGlobal("history", {
      state: null,
      replaceState: (_s: unknown, _t: string, to: string) => {
        const next = new URL(to, href);
        if (next.origin !== parsed.origin) throw new DOMException("another origin", "SecurityError");
        href = next.toString();
      },
    });
  };
  const address = (): string => href.replace("http://127.0.0.1:4567", "");

  it("returns the one token and strips it, keeping the route", () => {
    at("http://127.0.0.1:4567/#/b/web/i/3&token=fake-a");
    expect(stripToken()).toEqual({ token: "fake-a" });
    expect(address()).toBe("/#/b/web/i/3");
    at("http://127.0.0.1:4567/#token=fake-a&token=fake-a");
    expect(stripToken()).toEqual({ token: "fake-a" });
    expect(address()).toBe("/");
  });

  it("strips every token and calls the link invalid when it carries several, malformed or unusual ones", () => {
    for (const url of [
      "http://127.0.0.1:4567/#token=fake-b&token=fake-a&token=fake-b",
      "http://127.0.0.1:4567/#token=%",
      "http://127.0.0.1:4567/#token=%E0%A4%A",
      "http://127.0.0.1:4567/#/b/web&TOKEN=fake-a",
      "http://127.0.0.1:4567/#%74oken=fake-a",
      "http://127.0.0.1:4567/#/b/web&amp;token=fake-a",
      "http://127.0.0.1:4567/#/b/web%26token=fake-a",
      "http://127.0.0.1:4567/?token=fake-a#/b/web",
      "http://127.0.0.1:4567/?token=fake-b#token=fake-a",
    ]) {
      at(url);
      expect(stripToken(), url).toBe("invalid");
      expect(/token/i.test(decodeURIComponent(address().replace(/%(?![0-9a-f]{2})/gi, ""))), url).toBe(false);
    }
  });

  // PR #93 gate: a path that starts with `//` reads as another origin unless the origin is explicit.
  it("strips the token from a page whose path starts with //", () => {
    at("http://127.0.0.1:4567//other.example/#/b/web&token=fake-a");
    expect(stripToken()).toEqual({ token: "fake-a" });
    expect(address()).toBe("//other.example/#/b/web");
  });

  it("leaves an address without a token alone", () => {
    at("http://127.0.0.1:4567/?x=1#/b/tokens/i/2");
    expect(stripToken()).toBeNull();
    expect(address()).toBe("/?x=1#/b/tokens/i/2");
  });
});

// PR #93 review run 3: localStorage has no compare-and-set, so every write of
// the stored token takes one same-origin Web Lock; a vetted token stored
// compare-and-set never overwrites a token another tab wrote under the lock
// first. Two "tabs" share one storage and one fake lock manager here.
describe("token writes under the same-origin lock", () => {
  it("the client exports only the compared write of the stored token", () => {
    expect(Object.keys(client).filter((name) => /^keep/.test(name))).toEqual(["keepTokenIf"]);
  });

  it("a token store writes nothing when storage already holds a token", () => {
    const writes: string[] = [];
    const data = new Map<string, string>([["board.token", "fake-tab-a"]]);
    vi.stubGlobal("localStorage", {
      getItem: (k: string) => data.get(k) ?? null,
      setItem: (k: string, v: string) => void (writes.push(v), data.set(k, v)),
      removeItem: (k: string) => void data.delete(k),
    });
    vi.stubGlobal("navigator", undefined);
    keepTokenIf(null, "fake-tab-a");
    data.set("board.token", "fake-tab-b");
    keepTokenIf(null, "fake-tab-a");
    keepTokenIf("fake-tab-b", "fake-tab-b");
    expect(writes, "no write").toEqual([]);
    vi.stubGlobal("localStorage", undefined);
  });

  it("a compare-and-set queued behind another tab's write sees it and does not overwrite it", async () => {
    const data = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (k: string) => data.get(k) ?? null,
      setItem: (k: string, v: string) => void data.set(k, v),
      removeItem: (k: string) => void data.delete(k),
    });
    // A FIFO lock manager: each request runs once the one before it settled.
    let tail: Promise<unknown> = Promise.resolve();
    const requested: string[] = [];
    vi.stubGlobal("navigator", {
      locks: {
        request: (name: string, cb: () => unknown) => {
          requested.push(name);
          const run = tail.then(() => cb());
          tail = run.catch(() => undefined);
          return run;
        },
      },
    });
    // Tab B holds the lock while it writes its own token (a slow write).
    let releaseB: () => void = () => undefined;
    const bHeld = new Promise<void>((r) => (releaseB = r));
    void (globalThis as unknown as { navigator: { locks: LockManager } }).navigator.locks.request("board.token", async () => {
      await bHeld;
      data.set("board.token", "fake-tab-b");
    });
    // Tab A decided with nothing stored, and stores compare-and-set now.
    keepTokenIf(null, "fake-tab-a");
    releaseB();
    await tail;
    await tail;
    expect(requested.every((name) => name === "board.token") && requested.length === 2, "both writes took the token lock").toBe(true);
    expect(data.get("board.token") === "fake-tab-b", "tab B's token was not overwritten").toBe(true);
    vi.stubGlobal("navigator", undefined);
    vi.stubGlobal("localStorage", undefined);
  });

  // PR #93 review run 5: a queued forget hides only its own rejected token.
  it("a forget queued behind another tab's write hides only the rejected token, never the other tab's", async () => {
    const data = new Map<string, string>([["board.token", "fake-rejected"]]);
    vi.stubGlobal("localStorage", {
      getItem: (k: string) => data.get(k) ?? null,
      setItem: (k: string, v: string) => void data.set(k, v),
      removeItem: (k: string) => void data.delete(k),
    });
    let tail: Promise<unknown> = Promise.resolve();
    vi.stubGlobal("navigator", {
      locks: {
        request: (_name: string, cb: () => unknown) => {
          const run = tail.then(() => cb());
          tail = run.catch(() => undefined);
          return run;
        },
      },
    });
    // Tab B holds the lock; this tab's forget of its rejected token waits behind it.
    let releaseB: () => void = () => undefined;
    const bHeld = new Promise<void>((r) => (releaseB = r));
    let storeB: () => void = () => undefined;
    const bReady = new Promise<void>((r) => (storeB = r));
    void (globalThis as unknown as { navigator: { locks: LockManager } }).navigator.locks.request("board.token", async () => {
      storeB();
      await bHeld;
    });
    await bReady;
    forgetToken("fake-rejected");
    expect(storedToken() === null, "the rejected token is hidden at once").toBe(true);
    // Tab B stores its own token while this tab's forget is still queued.
    data.set("board.token", "fake-tab-b");
    expect(storedToken() === "fake-tab-b", "tab B's token stays visible, so a link asks before it replaces it").toBe(true);
    releaseB();
    await tail;
    await tail;
    expect(data.get("board.token") === "fake-tab-b" && storedToken() === "fake-tab-b", "the forget left tab B's token").toBe(true);
    vi.stubGlobal("navigator", undefined);
    vi.stubGlobal("localStorage", undefined);
  });
});

describe("ApiClient board observation", () => {
  it("records named board labels for the hosted session", () => {
    const api = new ApiClient("bat_secret");
    expect(api.boardLabel("brd_local", "local")).toBe("local");
    expect(api.shownBoards).toBeNull();
    api.shownBoards = new Set();
    expect(api.boardLabel("brd_target", "target")).toBe("target");
    expect(api.boardLabel("brd_source", "source")).toBe("source");
    expect(api.boardLabel("brd_other", "")).toBe("");
    expect(api.boardLabel("brd_other", "brd_other")).toBe("brd_other");
    expect([...api.shownBoards]).toEqual(["brd_target", "brd_source"]);
  });

  it("keeps transport methods private at runtime", () => {
    const api = new ApiClient("bat_secret");
    expect("send" in api).toBe(false);
    expect("request" in api).toBe(false);
  });

  it("records display RPC boards in hosted mode and skips cancelled, raw, or inbox/event replies", async () => {
    const replies: Record<string, unknown> = {
      list_boards: { items: [{ id: "brd_list" }] },
      find_items: { items: [{ board_id: "brd_find" }] },
      query_items: { items: [{ board_id: "brd_flat" }], groups: [{ items: [{ board_id: "brd_group" }] }] },
      get_board_view: { board: { id: "brd_view" } },
      get_board: { board: { id: "brd_board" } },
      get_item: { item: { board_id: "brd_item" } },
      get_unified_column: { items: [{ board_id: "brd_unified" }] },
      resolve_items: { items: [{ ref: "ops#1", item: { board_id: "brd_resolved" } }] },
      list_favorites: { items: ["tsk_fav"] },
      list_inbox: { items: [{ id: "msg_1", ref: { board: "brd_inbox" } }] },
      inbox_after: { events: [{ data: { message: { ref: { board: "brd_inbox_after" } } } }] },
      events_after: { events: [{ board: "brd_events_after" }] },
    };
    vi.stubGlobal("fetch", vi.fn(async (_url: string, init?: RequestInit) => {
      const { method } = JSON.parse(String(init?.body)) as { method: string };
      return new Response(JSON.stringify({ ok: true, result: replies[method] ?? {} }), { status: 200 });
    }));
    const client = new ApiClient("bat_secret");
    await client.rpc("list_boards", {});
    expect(client.shownBoards).toBeNull();

    client.shownBoards = new Set();
    const wrapped = (method: Parameters<ApiClient["rpc"]>[0], params: Parameters<ApiClient["rpc"]>[1], signal?: AbortSignal) =>
      client.rpc(method, params as never, signal);
    await wrapped("list_boards", {});
    await wrapped("find_items", { title: "x" });
    await wrapped("query_items", { all_boards: true, kind: "task", filter: "waiting:@me" });
    await wrapped("get_board_view", { board: "brd_view", kind: "task" });
    await wrapped("list_favorites", {});
    await wrapped("list_inbox", {});
    await wrapped("inbox_after", { after: "dbs.1.a", limit: 10 });
    await wrapped("events_after", { after: "dbs.1.a", boards: [], limit: 10, budgeted: true });
    const cancelled = new AbortController();
    cancelled.abort();
    replies.list_boards = { items: [{ id: "brd_cancelled" }] };
    await wrapped("list_boards", {}, cancelled.signal);
    expect([...client.shownBoards]).toEqual(["brd_list", "brd_find", "brd_flat", "brd_group", "brd_view"]);
  });

  it.each([
    ["get_board", { board: "brd_board" }, { board: { id: "brd_board" } }, "brd_board"],
    ["get_item", { item: "tsk_1" }, { item: { board_id: "brd_item" } }, "brd_item"],
    ["get_unified_column", { category: "active" }, { items: [{ board_id: "brd_unified" }] }, "brd_unified"],
    ["resolve_items", { refs: ["ops#1"] }, { items: [{ ref: "ops#1", item: { board_id: "brd_resolved" } }] }, "brd_resolved"],
  ] as const)("records the board from %s replies in hosted mode", async (method, params, result, expected) => {
    respond(200, { ok: true, result });
    const client = new ApiClient("bat_secret");
    client.shownBoards = new Set();
    await client.rpc(method, params as never);
    expect([...client.shownBoards]).toEqual([expected]);
  });

  it("keeps background reads unobserved and rawRpc private to ApiClient", async () => {
    const replies: Record<string, unknown> = {
      list_boards: { items: [{ id: "brd_bg" }] },
      find_items: { items: [{ id: "tsk_w", board_id: "brd_wait", number: 1, title: "Wait" }] },
      get_board: { board: { id: "brd_wait", slug: "wait", name: "Waiting work" } },
      list_agents: { items: [] },
    };
    vi.stubGlobal("fetch", vi.fn(async (_url: string, init?: RequestInit) => {
      const { method } = JSON.parse(String(init?.body)) as { method: string };
      return new Response(JSON.stringify({ ok: true, result: replies[method] ?? {} }), { status: 200 });
    }));
    const api = new ApiClient("bat_secret");
    api.shownBoards = new Set();
    // @ts-expect-error rawRpc is private to ApiClient
    void api.rawRpc;
    const { signal } = new AbortController();
    expect(await api.compareBoardsPage(undefined, signal)).toEqual({ items: ["brd_bg"] });
    expect(await api.waitingBoardDetails("brd_wait", signal)).toEqual({ id: "brd_wait", slug: "wait", name: "Waiting work" });
    const feed = new WaitingFeed(api.rpc, "agt_me", () => {}, api);
    await feed.load();
    await Promise.resolve();
    expect([...api.shownBoards]).toEqual([]);
    expect(feed.items.map(({ id }) => id)).toEqual(["tsk_w"]);
    expect(feed.rpc).toBe(api.rpc);
    await feed.rpc("get_board", { board: "brd_wait" });
    expect([...api.shownBoards]).toEqual(["brd_wait"]);
    feed.dispose();
  });

  it("finds local title search results without AbortSignal.any", async () => {
    const card = { id: "tsk_1", board_id: "brd_a", number: 4, title: "Alpha task", status_id: "sts_1", status_category: "active" };
    respond(200, { ok: true, result: { items: [card] } });
    const api = new ApiClient("bat_local");
    api.manifest = { features: ["item.title_search"], methods: ["find_items"] } as ApiClient["manifest"];
    const original = Object.getOwnPropertyDescriptor(AbortSignal, "any");
    Object.defineProperty(AbortSignal, "any", { value: undefined, configurable: true });
    try {
      const session = new AbortController();
      const provider = titleSearch("tasks", api, {
        kind: "task",
        slugOf: () => "ops",
        describe: () => ({ open: () => {} }),
      }, session.signal);
      const query = new AbortController();
      const rows = await provider!.search("Alpha", query.signal);
      expect(rows.map((row) => row.id)).toEqual(["tsk_1"]);
      expect(api.shownBoards).toBeNull();
    } finally {
      if (original) Object.defineProperty(AbortSignal, "any", original);
    }
  });
});
