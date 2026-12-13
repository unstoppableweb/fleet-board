import { describe, expect, it, vi } from "vitest";
import { ApiError } from "./client";
import { EventStream, SseParser } from "./sse";

describe("SseParser", () => {
  it("parses ids, events, multi-line data, comments and CRLF", () => {
    const parser = new SseParser();
    const out = parser.feed(": hb\r\n\r\nid: c1\r\nevent: item_moved\r\ndata: a\r\ndata: b\r\n\r\n");
    expect(out).toEqual([{ id: "c1", event: "item_moved", data: "a\nb" }]);
  });

  it("buffers partial lines, split CRLF and split UTF-8 across chunks", () => {
    const parser = new SseParser();
    const bytes = new TextEncoder().encode("id: 7\ndata: héllo\r\n\r\n");
    const out = [];
    for (const byte of bytes) out.push(...parser.feed(new Uint8Array([byte])));
    expect(out).toEqual([{ id: "7", event: null, data: "héllo" }]);
  });

  it("keeps the last id for later messages and resets event names", () => {
    const parser = new SseParser();
    const out = parser.feed("id: 1\nevent: x\ndata: one\n\ndata: two\n\nevent: reset\ndata: {}\n\n");
    expect(out.map((m) => [m.id, m.event, m.data])).toEqual([
      ["1", "x", "one"],
      ["1", null, "two"],
      ["1", "reset", "{}"],
    ]);
  });

  it("ignores messages without data and ids containing NUL", () => {
    const parser = new SseParser();
    expect(parser.feed("event: x\n\nid: a\0b\ndata: z\n\n")).toEqual([{ id: null, event: null, data: "z" }]);
  });
});

describe("EventStream", () => {
  it.each(["poll", "reconnect"])("reloads a snapshot when its board selector returns 404 during %s", async (mode) => {
    vi.useFakeTimers();
    vi.stubGlobal("navigator", {});
    const poll = vi.fn(async () => {
      throw new ApiError({ code: "not_found", message: "board not found", retryable: false }, 404);
    });
    const fetch = vi.fn()
      .mockResolvedValueOnce(new Response(": heartbeat\n\n"))
      .mockResolvedValue(new Response(null, { status: 404 }));
    const handlers = { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() };
    const stream = new EventStream({
      token: "test", board: "selected", after: "dbs_a.3.t", resetOnSelectorNotFound: true,
      fetch, minDelay: 20, handlers, ...(mode === "poll" ? { poll } : {}),
    });
    try {
      await vi.advanceTimersByTimeAsync(400);
      expect(handlers.reset).toHaveBeenCalledTimes(1);
      expect(handlers.unauthorized).not.toHaveBeenCalled();
      expect(mode === "poll" ? poll : fetch).toHaveBeenCalledTimes(mode === "poll" ? 1 : 2);
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("continues a filtered page, then reloads before applying a reset batch", async () => {
    vi.useFakeTimers();
    const request = vi.fn(async (_name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) => use(null));
    vi.stubGlobal("navigator", { locks: { request } });
    const after = "dbs_a.3.t";
    const next = "dbs_a.4.t";
    const poll = vi.fn<(cursor: string) => Promise<{ events: { cursor: string }[]; cursor: string; has_more?: boolean; snapshot_required?: boolean }>>()
      .mockResolvedValueOnce({ events: [], cursor: next, has_more: true })
      .mockResolvedValueOnce({ events: [{ cursor: "dbs_a.5.t" }], cursor: "dbs_a.5.t", snapshot_required: true });
    const handlers = { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() };
    const stream = new EventStream({ token: "test", after, poll, handlers });
    try {
      await vi.advanceTimersByTimeAsync(20);
      expect(poll.mock.calls.map(([cursor]) => cursor)).toEqual([after, next]);
      expect(handlers.reset).toHaveBeenCalledTimes(1);
      expect(handlers.event).not.toHaveBeenCalled();
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("keeps polling with a private cursor until it has a durable event cursor", async () => {
    vi.useFakeTimers();
    const privateCursor = "dbs_a.9223372036854775808.t";
    const durable = "dbs_a.5.t";
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) =>
      use(Date.now() >= 5000 ? { name, mode: "exclusive" } : null));
    vi.setSystemTime(0);
    vi.stubGlobal("navigator", { locks: { request } });
    const poll = vi.fn(async () => ({ events: [], cursor: Date.now() < 9000 ? privateCursor : durable }));
    const fetch = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => new Response(": heartbeat\n\n"));
    const handlers = { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() };
    const stream = new EventStream({ token: "test", after: "dbs_a.3.t", poll, fetch, handlers });
    try {
      await vi.advanceTimersByTimeAsync(8000);
      expect(fetch).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(10000);
      expect(fetch.mock.calls.length).toBeGreaterThan(0);
      expect(vi.mocked(fetch).mock.calls[0]?.[1]?.headers).toMatchObject({ "Last-Event-ID": durable });
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("releases its stream slot and polls from the last event after SSE stops", async () => {
    let held = false;
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) => {
      held = true;
      try {
        return await use({ name, mode: "exclusive" });
      } finally {
        held = false;
      }
    });
    vi.stubGlobal("navigator", { locks: { request } });
    const cursor = "dbs_a.4.t";
    const fetch = vi.fn(async () => new Response(
      `id: ${cursor}\nevent: item_moved\ndata: {"cursor":"${cursor}"}\n\n`,
    ));
    const poll = vi.fn(async (after: string) => {
      expect(held).toBe(false);
      return { events: [], cursor: after };
    });
    const state = vi.fn();
    const stream = new EventStream({
      token: "test",
      after: "dbs_a.3.t",
      fetch,
      poll,
      minDelay: 20,
      handlers: { event: vi.fn(), reset: vi.fn(), state, unauthorized: vi.fn() },
    });
    try {
      await vi.waitFor(() => expect(poll).toHaveBeenCalledWith(cursor, 100, expect.any(AbortSignal)), { timeout: 750 });
      expect(state).toHaveBeenLastCalledWith("live");
      expect(fetch).toHaveBeenCalledTimes(1);
      expect(request).toHaveBeenCalledTimes(1);
      expect(held).toBe(false);
    } finally {
      stream.close();
      vi.unstubAllGlobals();
    }
  });

  it("fails a stream that sends no bytes for two heartbeats and reads from the cursor", async () => {
    vi.useFakeTimers();
    let held = false;
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) => {
      held = true;
      try {
        return await use({ name, mode: "exclusive" });
      } finally {
        held = false;
      }
    });
    vi.stubGlobal("navigator", { locks: { request } });
    const cursor = "dbs_a.3.t";
    const fetch = vi.fn<typeof globalThis.fetch>(async (_url, init) => {
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(new TextEncoder().encode(": ping\n\n"));
          init?.signal?.addEventListener("abort", () => controller.error(new DOMException("aborted", "AbortError")));
        },
      });
      return new Response(body, { status: 200 });
    });
    const poll = vi.fn(async (after: string) => ({ events: [], cursor: after }));
    const stream = new EventStream({
      token: "test",
      after: cursor,
      fetch,
      poll,
      minDelay: 20,
      handlers: { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() },
    });
    try {
      await vi.advanceTimersByTimeAsync(29_000);
      expect(poll).not.toHaveBeenCalled();
      expect(held).toBe(true);
      expect(fetch).toHaveBeenCalledOnce();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(poll).toHaveBeenCalledWith(cursor, 100, expect.any(AbortSignal));
      expect(held).toBe(false);
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("reads again from the same cursor after a budget stop", async () => {
    vi.useFakeTimers();
    const request = vi.fn(async (_name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) => use(null));
    vi.stubGlobal("navigator", { locks: { request } });
    const cursor = "dbs_a.3.t";
    const poll = vi.fn(async (after: string) => ({ events: [], cursor: after })).mockRejectedValueOnce(new ApiError({
      code: "unavailable", message: "Please retry.", details: { reason: "query_budget" }, retryable: true,
    }, 200));
    const handlers = { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() };
    const stream = new EventStream({ token: "test", after: cursor, poll, minDelay: 20, handlers });
    try {
      await vi.advanceTimersByTimeAsync(1_600);
      expect(handlers.reset).not.toHaveBeenCalled();
      expect(poll.mock.calls.slice(0, 2).map(([after]) => after)).toEqual([cursor, cursor]);
      expect(handlers.state).toHaveBeenNthCalledWith(3, "live");
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("retries a guarded poll at the same cursor and stops on unauthorized", async () => {
    const now = vi.spyOn(Date, "now").mockReturnValue(0);
    const request = vi.fn(async (_name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) => use(null));
    vi.stubGlobal("navigator", { locks: { request } });
    const cursor = "dbs_a.3.t";
    const poll = vi.fn()
      .mockImplementationOnce(async () => {
        now.mockReturnValue(6_000);
        throw new ApiError({ code: "unavailable", message: "Please retry.", retryable: true }, 503);
      })
      .mockRejectedValue(new ApiError({ code: "unauthorized", message: "Unauthorized.", retryable: false }, 401));
    const unauthorized = vi.fn();
    const reset = vi.fn();
    const stream = new EventStream({
      token: "test",
      after: cursor,
      poll,
      minDelay: 20,
      handlers: { event: vi.fn(), reset, state: vi.fn(), unauthorized },
    });
    try {
      await vi.waitFor(() => expect(unauthorized).toHaveBeenCalledOnce(), { timeout: 750 });
      expect(poll.mock.calls.map(([after]) => after)).toEqual([cursor, cursor]);
      expect(poll.mock.calls[1]?.[2].aborted).toBe(true);
      expect(stream.resumePoint).toBe(cursor);
      expect(reset).not.toHaveBeenCalled();
      expect(request).toHaveBeenCalledTimes(4);
    } finally {
      stream.close();
      now.mockRestore();
      vi.unstubAllGlobals();
    }
  });

  it.each([undefined, "query_busy"])("uses a free stream slot after repeated 503s (reason: %s)", async (reason) => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    let available = false;
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) =>
      use(available ? { name, mode: "exclusive" } : null),
    );
    vi.stubGlobal("navigator", { locks: { request } });
    const cursor = "dbs_a.3.t";
    const busy = new ApiError({ code: "unavailable", message: "Busy.", details: reason ? { reason } : undefined, retryable: true }, 503);
    const poll = vi.fn().mockRejectedValueOnce(busy).mockImplementationOnce(async () => {
      vi.setSystemTime(6_000);
      available = true;
      throw busy;
    });
    const fetch = vi.fn<typeof globalThis.fetch>().mockResolvedValue(new Response(": live\n\n"));
    const stream = new EventStream({
      token: "test",
      after: cursor,
      poll,
      fetch,
      minDelay: 20,
      handlers: { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() },
    });
    try {
      await vi.advanceTimersByTimeAsync(25);
      expect(poll.mock.calls.map(([after]) => after)).toEqual([cursor, cursor]);
      await vi.advanceTimersByTimeAsync(50);
      expect(fetch).toHaveBeenCalledWith(expect.any(String), expect.objectContaining({
        headers: expect.objectContaining({ "Last-Event-ID": cursor }),
      }));
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("aborts a stalled poll and uses a free slot at the same cursor", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    let available = false;
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) =>
      use(available ? { name, mode: "exclusive" } : null),
    );
    vi.stubGlobal("navigator", { locks: { request } });
    const cursor = "dbs_a.3.t";
    const poll = vi.fn((_after: string, _limit: number, signal: AbortSignal) => new Promise<never>((_resolve, reject) => {
      signal.addEventListener("abort", () => reject(signal.reason), { once: true });
    }));
    const fetch = vi.fn<typeof globalThis.fetch>().mockResolvedValue(new Response(": live\n\n"));
    const stream = new EventStream({
      token: "test",
      after: cursor,
      poll,
      fetch,
      minDelay: 20,
      handlers: { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() },
    });
    try {
      await vi.advanceTimersByTimeAsync(0);
      available = true;
      await vi.advanceTimersByTimeAsync(5_025);
      expect(poll).toHaveBeenCalledOnce();
      expect(poll.mock.calls[0]?.[2].aborted).toBe(true);
      expect(fetch).toHaveBeenCalledWith(expect.any(String), expect.objectContaining({
        headers: expect.objectContaining({ "Last-Event-ID": cursor }),
      }));
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("releases a slot when the stream headers stall and polls at the same cursor", async () => {
    vi.useFakeTimers();
    const released = vi.fn();
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) => {
      try {
        return await use({ name, mode: "exclusive" });
      } finally {
        released();
      }
    });
    vi.stubGlobal("navigator", { locks: { request } });
    const cursor = "dbs_a.3.t";
    const fetch = vi.fn((_url: RequestInfo | URL, init?: RequestInit) => new Promise<never>((_resolve, reject) => {
      const signal = init?.signal;
      signal?.addEventListener("abort", () => reject(signal.reason), { once: true });
    }));
    const poll = vi.fn(async (after: string) => ({ events: [], cursor: after }));
    const stream = new EventStream({
      token: "test",
      after: cursor,
      fetch,
      poll,
      minDelay: 20,
      handlers: { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() },
    });
    try {
      await vi.advanceTimersByTimeAsync(5_025);
      expect(fetch.mock.calls[0]?.[1]?.signal?.aborted).toBe(true);
      expect(released).toHaveBeenCalledOnce();
      expect(poll).toHaveBeenCalledWith(cursor, 100, expect.any(AbortSignal));
      expect(stream.resumePoint).toBe(cursor);
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("backs off stream tries while short reads work", async () => {
    vi.useFakeTimers();
    const random = vi.spyOn(Math, "random").mockReturnValue(0);
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) =>
      use({ name, mode: "exclusive" }),
    );
    vi.stubGlobal("navigator", { locks: { request } });
    const poll = vi.fn(async (after: string) => ({ events: [], cursor: after }));
    const tries: number[] = [];
    const fetch = vi.fn(async () => {
      tries.push(Date.now());
      return new Response(null, { status: 503 });
    });
    const stream = new EventStream({
      token: "test",
      after: "dbs_a.3.t",
      fetch,
      poll,
      handlers: { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() },
    });
    try {
      await vi.advanceTimersByTimeAsync(200_000);
      expect(tries.length).toBeGreaterThanOrEqual(5);
      const [first = 0, second = 0, third = 0] = tries.slice(1, 4).map((at, index) => at - (tries[index] ?? 0));
      expect(second).toBeGreaterThan(first);
      expect(third).toBeGreaterThan(second);
      expect(third).toBeGreaterThanOrEqual(20_000);
    } finally {
      stream.close();
      random.mockRestore();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("reads once before it reopens a stream after repeated stream failures", async () => {
    vi.useFakeTimers();
    const request = vi.fn(async (name: string, _options: LockOptions, use: LockGrantedCallback<Promise<boolean>>) =>
      use({ name, mode: "exclusive" }),
    );
    vi.stubGlobal("navigator", { locks: { request } });
    const poll = vi.fn(async (after: string) => ({ events: [], cursor: after }));
    const readsBeforeStream: number[] = [];
    const fetch = vi.fn(async () => {
      readsBeforeStream.push(poll.mock.calls.length);
      return new Response(null, { status: 503 });
    });
    const stream = new EventStream({
      token: "test",
      after: "dbs_a.3.t",
      fetch,
      poll,
      minDelay: 8_000,
      maxDelay: 8_000,
      handlers: { event: vi.fn(), reset: vi.fn(), state: vi.fn(), unauthorized: vi.fn() },
    });
    try {
      await vi.advanceTimersByTimeAsync(400_000);
      expect(readsBeforeStream.length).toBeGreaterThanOrEqual(6);
      for (const [index, reads] of readsBeforeStream.slice(1).entries()) {
        expect(reads).toBeGreaterThan(readsBeforeStream[index] ?? 0);
      }
    } finally {
      stream.close();
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("follows another path (the private inbox stream), resuming from the given cursor", async () => {
    const requests: { url: string; headers: Record<string, string> }[] = [];
    const events: unknown[] = [];
    const body = 'id: dbs_a.4.t\nevent: message_received\ndata: {"cursor":"dbs_a.4.t","seq":4,"at":1,"kind":"message_received","data":{}}\n\n';
    let resolveSeen: () => void = () => undefined;
    const seen = new Promise<void>((resolve) => (resolveSeen = resolve));
    const fetch = (async (url: string, init: RequestInit) => {
      requests.push({ url, headers: init.headers as Record<string, string> });
      return new Response(body, { status: 200, headers: { "Content-Type": "text/event-stream" } });
    }) as unknown as typeof globalThis.fetch;
    const stream = new EventStream({
      token: "bat_secret",
      path: "/api/v1/inbox/events",
      after: "dbs_a.3.t",
      fetch,
      minDelay: 10_000,
      handlers: {
        event: (envelope) => {
          events.push(envelope);
          resolveSeen();
        },
        reset: () => undefined,
        state: () => undefined,
        unauthorized: () => undefined,
      },
    });
    await seen;
    stream.close();
    expect(requests[0]?.url).toBe("/api/v1/inbox/events");
    expect(requests[0]?.headers["Last-Event-ID"]).toBe("dbs_a.3.t");
    expect(events).toHaveLength(1);
    expect(stream.resumePoint).toBe("dbs_a.4.t");
  });

  it("keeps presence frames off the durable path across a reset and a reconnect, with and without the opt-in", async () => {
    const presence = (agent: string, counter: number): string =>
      `event: presence\ndata: {"agent":{"id":"${agent}","name":"${agent}"},"presence":{"state":"active"},"presence_rev":{"incarnation":"inc_1","counter":${counter}}}\n\n`;
    const durable = (seq: number): string =>
      `id: dbs_a.${seq}.t\nevent: item_moved\ndata: {"cursor":"dbs_a.${seq}.t","seq":${seq},"at":1,"actor":null,"actor_name":"","kind":"item_moved","data":{}}\n\n`;
    // A frame before any id, frames between events (the parser repeats the
    // last id on id-less frames), then a reset.
    const body =
      presence("agt_a", 1) +
      durable(4) +
      presence("agt_b", 2) +
      presence("agt_a", 3) +
      durable(5) +
      presence("agt_b", 4);
    const presenceResync = "event: presence_resync\ndata: {}\n\n";
    const resetFrame = "event: reset\ndata: {}\n\n";
    for (const optIn of [true, false]) {
      const urls: string[] = [];
      const events: number[] = [];
      const frames: number[] = [];
      let connected = 0;
      let resolveReset: () => void = () => undefined;
      const reset = new Promise<void>((resolve) => (resolveReset = resolve));
      const fetch = (async (url: string) => {
        urls.push(url);
        return new Response(body + (optIn ? presenceResync : "") + resetFrame, {
          status: 200,
          headers: { "Content-Type": "text/event-stream" },
        });
      }) as unknown as typeof globalThis.fetch;
      const stream = new EventStream({
        token: "bat_secret",
        board: "brd_b",
        after: "dbs_a.3.t",
        presence: optIn,
        fetch,
        minDelay: 10_000,
        handlers: {
          event: (envelope) => events.push(envelope.seq),
          presence: optIn ? (frame) => frames.push(frame.presence_rev.counter) : undefined,
          connected: () => (connected += 1),
          reset: resolveReset,
          state: () => undefined,
          unauthorized: () => undefined,
        },
      });
      await reset;
      stream.close();
      expect(urls).toEqual([optIn ? "/api/v1/events?board=brd_b&presence=1" : "/api/v1/events?board=brd_b"]);
      expect(events).toEqual([4, 5]);
      expect(frames).toEqual(optIn ? [1, 2, 3, 4] : []);
      expect(stream.resumePoint).toBe("dbs_a.5.t");
      expect(connected).toBe(optIn ? 2 : 1);
    }

    // A reconnect resumes from the last durable id, not a frame, and reports each connection.
    const frame = 'event: presence\ndata: {"agent":{"id":"agt_a","name":"a"},"presence":{"state":"inactive"},"presence_rev":{"incarnation":"inc_1","counter":7}}\n\n';
    const bodies = [
      `id: dbs_a.4.t\nevent: item_moved\ndata: {"cursor":"dbs_a.4.t","seq":4,"at":1,"actor":null,"actor_name":"","kind":"item_moved","data":{}}\n\n${frame}`,
      frame,
    ];
    const resumes: string[] = [];
    let connected = 0;
    let resolveSecond: () => void = () => undefined;
    const second = new Promise<void>((resolve) => (resolveSecond = resolve));
    const fetch = (async (_url: string, init: RequestInit) => {
      resumes.push((init.headers as Record<string, string>)["Last-Event-ID"] ?? "");
      return new Response(bodies[resumes.length - 1] ?? "", { status: 200, headers: { "Content-Type": "text/event-stream" } });
    }) as unknown as typeof globalThis.fetch;
    const stream = new EventStream({
      token: "bat_secret",
      board: "brd_b",
      after: "dbs_a.3.t",
      presence: true,
      fetch,
      minDelay: 1,
      maxDelay: 1,
      handlers: {
        event: () => undefined,
        presence: () => {
          if (resumes.length === 2) resolveSecond();
        },
        connected: () => (connected += 1),
        reset: () => undefined,
        state: () => undefined,
        unauthorized: () => undefined,
      },
    });
    await second;
    stream.close();
    expect(resumes).toEqual(["dbs_a.3.t", "dbs_a.4.t"]);
    expect(connected).toBe(2);
    expect(stream.resumePoint).toBe("dbs_a.4.t");
  });
});
