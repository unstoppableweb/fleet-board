import { describe, expect, it } from "vitest";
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
