import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HELLO_RETRY_MS, SessionManager, waitingEntry, type SessionClient, type SessionState } from "./session";

class FakeClient implements SessionClient {
  onUnauthorized: (() => void) | null = null;
  /** Hello requests sent so far. */
  asked = 0;
  private settle: { resolve: (welcome: { agent?: unknown }) => void; reject: (error: unknown) => void } | null = null;
  constructor(readonly name: string) {}
  hello(): Promise<{ agent?: unknown }> {
    this.asked += 1;
    return new Promise<{ agent?: unknown }>((resolve, reject) => {
      this.settle = { resolve, reject };
    });
  }
  /** Hello answers; `agent: null` is a welcome without an identity. */
  answer(agent: unknown = { id: "me" }): void {
    this.settle?.resolve({ agent });
  }
  refuse(): void {
    this.settle?.reject({ code: "unauthorized", message: "bad token" });
  }
  /** A credential change of the agent is in flight: a retryable 503. */
  pending(): void {
    this.settle?.reject({ code: "unavailable", message: "a credential change is in progress; send the request again", retryable: true });
  }
  /** The daemon is unreachable (restarting): no answer at all. */
  fail(): void {
    this.settle?.reject({ code: "unavailable", message: "connection refused" });
  }
}

async function flush(): Promise<void> {
  for (let i = 0; i < 3; i += 1) await Promise.resolve();
}

function sessions(): { manager: SessionManager<FakeClient>; log: Array<[string | null, SessionState]>; forgotten: () => number } {
  const log: Array<[string | null, SessionState]> = [];
  let forgotten = 0;
  const manager = new SessionManager<FakeClient>(
    (token) => new FakeClient(token),
    (client, state) => log.push([client?.name ?? null, state]),
    () => { forgotten += 1; },
  );
  return { manager, log, forgotten: () => forgotten };
}

describe("SessionManager", () => {
  it("checks a new token with hello before it is ready", async () => {
    const { manager, log } = sessions();
    manager.adopt("first");
    expect(manager.state).toBe("checking");
    manager.client?.answer();
    await flush();
    expect(manager.state).toBe("ready");
    expect(log).toEqual([["first", "checking"], ["first", "ready"]]);
  });

  it("ignores a late 401 from a superseded client, from its view or from itself", async () => {
    const { manager, forgotten } = sessions();
    manager.adopt("old");
    const old = manager.client;
    old?.answer();
    await flush();
    const oldView = old ? manager.unauthorizedFor(old) : (): void => undefined;

    manager.adopt("new");
    const next = manager.client;
    next?.answer();
    await flush();

    // A request the old view sent before the paste comes back 401 now.
    oldView();
    old?.onUnauthorized?.();
    expect(manager.client).toBe(next);
    expect(manager.state).toBe("ready");
    expect(forgotten()).toBe(0);

    // The current client's 401 still ends the session.
    if (next) manager.unauthorizedFor(next)();
    expect(manager.client).toBeNull();
    expect(manager.state).toBe("unauthorized");
    expect(forgotten()).toBe(1);
  });

  it("ignores a late hello answer from a superseded client", async () => {
    const { manager } = sessions();
    manager.adopt("old");
    const old = manager.client;
    manager.adopt("new");
    old?.refuse();
    await flush();
    expect(manager.client?.name).toBe("new");
    expect(manager.state).toBe("checking");
    old?.answer();
    manager.client?.answer();
    await flush();
    expect(manager.state).toBe("ready");
  });

  it("ends the session when hello refuses the current token", async () => {
    const { manager, forgotten } = sessions();
    manager.adopt("bad");
    manager.client?.refuse();
    await flush();
    expect(manager.state).toBe("unauthorized");
    expect(manager.client).toBeNull();
    expect(forgotten()).toBe(1);
  });

  it("keeps the token when hello meets a pending credential change", async () => {
    const { manager, forgotten } = sessions();
    manager.adopt("tab");
    const client = manager.client as FakeClient;
    client.pending();
    await flush();
    expect(manager.state).toBe("ready");
    expect(manager.client).toBe(client);
    expect(forgotten()).toBe(0);
    manager.dispose();
  });
});

describe("SessionManager identity", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("a hello that fails while the daemon restarts leaves the tab reconnecting, retries with backoff and heals signed in", async () => {
    const { manager, log } = sessions();
    manager.adopt("tab");
    const client = manager.client as FakeClient;
    client.fail();
    await flush();
    // Usable, not signed in yet: the views mount and show "Reconnecting…".
    expect(manager.state).toBe("ready");
    expect(manager.identity).toBe("reconnecting");
    expect(log).toEqual([["tab", "checking"], ["tab", "ready"]]);

    // Still down at the first retry: nothing is reported, the next wait is longer.
    await vi.advanceTimersByTimeAsync(HELLO_RETRY_MS[0] ?? 0);
    expect(client.asked).toBe(2);
    client.fail();
    await flush();
    expect(log).toHaveLength(2);
    await vi.advanceTimersByTimeAsync((HELLO_RETRY_MS[1] ?? 0) - 1);
    expect(client.asked).toBe(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(client.asked).toBe(3);

    // Back: the session is reported again, signed in, with the same client (no reload).
    client.answer();
    await flush();
    expect(manager.identity).toBe("signed-in");
    expect(manager.client).toBe(client);
    expect(log).toEqual([["tab", "checking"], ["tab", "ready"], ["tab", "ready"]]);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(client.asked).toBe(3);
  });

  it("recheck asks again at once while reconnecting, never twice at a time, and not once signed in", async () => {
    const { manager } = sessions();
    manager.adopt("tab");
    const client = manager.client as FakeClient;
    client.fail();
    await flush();
    manager.recheck(); // a stream reconnected
    manager.recheck(); // the window regained focus while that hello is on its way
    expect(client.asked).toBe(2);
    client.answer();
    await flush();
    expect(manager.identity).toBe("signed-in");
    manager.recheck();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(client.asked).toBe(2);
  });

  it("only a welcome without an agent is signed out; a 401 on a retry ends the session", async () => {
    const anonymous = sessions();
    anonymous.manager.adopt("tab");
    anonymous.manager.client?.answer(null);
    await flush();
    expect(anonymous.manager.state).toBe("ready");
    expect(anonymous.manager.identity).toBe("signed-out");

    const rejected = sessions();
    rejected.manager.adopt("tab");
    const client = rejected.manager.client as FakeClient;
    client.fail();
    await flush();
    expect(rejected.manager.identity).toBe("reconnecting");
    rejected.manager.recheck();
    client.refuse();
    await flush();
    expect(rejected.manager.state).toBe("unauthorized");
    expect(rejected.forgotten()).toBe(1);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(client.asked).toBe(2);
  });

  it("a newer token stops the older one's retries and starts its own backoff afresh", async () => {
    const { manager } = sessions();
    manager.adopt("old");
    const old = manager.client as FakeClient;
    old.fail();
    await flush();
    await vi.advanceTimersByTimeAsync(HELLO_RETRY_MS[0] ?? 0);
    old.fail(); // two failures: the old backoff now waits HELLO_RETRY_MS[1]
    await flush();

    manager.adopt("new");
    const next = manager.client as FakeClient;
    next.fail();
    await flush();
    // The new token's first retry comes after the first delay, from its own timer only.
    await vi.advanceTimersByTimeAsync((HELLO_RETRY_MS[0] ?? 0) - 1);
    expect(next.asked).toBe(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(next.asked).toBe(2);
    next.answer();
    await flush();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(next.asked).toBe(2);
    expect(old.asked).toBe(2);
    expect(manager.identity).toBe("signed-in");
  });
});

describe("waitingEntry (the header without a signed-in agent)", () => {
  const features = ["item.waiting"];
  it("is live signed in, disabled otherwise, hidden without the feature", () => {
    expect(waitingEntry("signed-in", features)).toBe("live");
    expect(waitingEntry("signed-out", features)).toBe("disabled");
    // Reconnecting, the manifest is not known yet: the entry stays, disabled.
    expect(waitingEntry("reconnecting", null)).toBe("disabled");
    expect(waitingEntry("signed-out", [])).toBe("hidden");
    expect(waitingEntry("signed-in", [])).toBe("hidden");
  });
});
