// The event stream over `fetch` (ARCHITECTURE §5, §9): EventSource cannot send
// the bearer token, so this reads `text/event-stream` itself, resumes with
// `Last-Event-ID` and reconnects with backoff. Framework-agnostic.
import { isPrivateCursor, type EventEnvelope, type PresenceFrame } from "./types";
import { errorCode, errorReason, isApiError, PROTOCOL } from "./client";

export interface SseMessage {
  id: string | null;
  event: string | null;
  data: string;
}

/** Incremental SSE parser (WHATWG rules: LF/CRLF/CR, comments, multi-line data). */
export class SseParser {
  private buffer = "";
  private lastId: string | null = null;
  private event: string | null = null;
  private data: string[] = [];
  private hasData = false;
  private readonly decoder = new TextDecoder();

  feed(chunk: Uint8Array | string): SseMessage[] {
    this.buffer += typeof chunk === "string" ? chunk : this.decoder.decode(chunk, { stream: true });
    const out: SseMessage[] = [];
    let start = 0;
    for (;;) {
      const lf = this.buffer.indexOf("\n", start);
      const cr = this.buffer.indexOf("\r", start);
      let end: number;
      let next: number;
      if (cr >= 0 && (lf < 0 || cr < lf)) {
        // A trailing CR may be the first half of CRLF: wait for more input.
        if (cr === this.buffer.length - 1) break;
        end = cr;
        next = this.buffer[cr + 1] === "\n" ? cr + 2 : cr + 1;
      } else if (lf >= 0) {
        end = lf;
        next = lf + 1;
      } else {
        break;
      }
      this.line(this.buffer.slice(start, end), out);
      start = next;
    }
    this.buffer = this.buffer.slice(start);
    return out;
  }

  private line(line: string, out: SseMessage[]): void {
    if (line === "") {
      if (this.hasData) out.push({ id: this.lastId, event: this.event, data: this.data.join("\n") });
      this.event = null;
      this.data = [];
      this.hasData = false;
      return;
    }
    if (line.startsWith(":")) return;
    const colon = line.indexOf(":");
    const field = colon < 0 ? line : line.slice(0, colon);
    let value = colon < 0 ? "" : line.slice(colon + 1);
    if (value.startsWith(" ")) value = value.slice(1);
    if (field === "data") {
      this.hasData = true;
      this.data.push(value);
    } else if (field === "event") {
      this.event = value;
    } else if (field === "id" && !value.includes("\0")) {
      this.lastId = value;
    }
  }
}

export type ConnectionState = "connecting" | "live" | "reconnecting" | "offline";

export interface StreamHandlers<E = EventEnvelope> {
  event(envelope: E): void;
  /** The resume point is invalid (`snapshot_required`): re-pull, then `restart`. */
  reset(): void;
  state(state: ConnectionState): void;
  unauthorized(): void;
  /**
   * An ephemeral `event: presence` frame (streams opened with `presence`).
   * It has no id: it never moves the resume point and never reaches `event`.
   */
  presence?(frame: PresenceFrame): void;
  /**
   * Every accepted connection, the first one and each reconnect, plus an
   * explicit `presence_resync` event after broadcast lag: presence frames are
   * not replayed, so a presence cache re-snapshots here.
   */
  connected?(): void;
}

export interface StreamOptions<E = EventEnvelope> {
  token: string;
  /** The board id the board stream is filtered to. */
  board?: string;
  /** Another stream than the board's (`/api/v1/inbox/events`). */
  path?: string;
  /** The selectors come from loaded board snapshots that a reset replaces. */
  resetOnSelectorNotFound?: boolean;
  /** First resume point: the snapshot's (or inbox list's) cursor. */
  after: string;
  /**
   * Opens the stream with `presence=1` (only when the manifest has the
   * `presence` feature): `presence` frames then interleave with events.
   */
  presence?: boolean;
  handlers: StreamHandlers<E>;
  poll?(after: string, limit: number, signal: AbortSignal): Promise<{ events: E[]; cursor: string; has_more?: boolean; snapshot_required?: boolean }>;
  /** Backoff bounds in ms. */
  minDelay?: number;
  maxDelay?: number;
  fetch?: typeof fetch;
}

const SSE_SLOTS = [0, 1, 2, 3].map((n) => `board.sse.${n}`);
const POLL_LIMIT = 100;
const WAIT_MS = 5_000;
const IDLE_MS = 30_000;
const MAX_SLOT_WAIT = 60_000;
const PRESENCE_POLL_MS = 15_000;
type StreamEnd = "reset" | "unauthorized" | "retry";

/** One live event stream with resume and reconnect; `close()` ends it for good. */
export class EventStream<E extends { cursor: string } = EventEnvelope> {
  private lastId: string;
  private readonly opts: StreamOptions<E>;
  private abort: AbortController | null = null;
  private closed = false;
  private attempt = 0;
  private sseFails = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private unlock: (() => void) | null = null;
  private slotAt = 0;
  private presAt = 0;
  private polled = false;

  constructor(opts: StreamOptions<E>) {
    this.opts = opts;
    this.lastId = opts.after;
    if (opts.poll) void this.open();
    else void this.connect();
  }

  get resumePoint(): string {
    return this.lastId;
  }

  close(): void {
    this.closed = true;
    if (this.timer) clearTimeout(this.timer);
    this.abort?.abort();
    this.release();
  }

  private release(): void {
    this.unlock?.();
    this.unlock = null;
  }

  private async open(): Promise<void> {
    if (isPrivateCursor(this.lastId)) {
      void this.poll();
      return;
    }
    try {
      const locks = navigator.locks;
      if (locks) for (const name of SSE_SLOTS) {
        if (this.closed) return;
        const used = await locks.request(name, { ifAvailable: true }, async (lock) => {
          if (!lock || this.closed) return false;
          const held = new Promise<void>((resolve) => { this.unlock = resolve; });
          void this.connect();
          await held;
          return true;
        });
        if (used) return;
      }
    } catch {
      // A browser can restrict access to Web Locks.
    }
    this.slotAt = Date.now() + WAIT_MS;
    void this.poll();
  }

  private step = (): void => {
    if (this.closed) return;
    if (Date.now() >= this.slotAt) void this.open();
    else void this.poll();
  };

  private arm() {
    const abort = this.abort = new AbortController();
    return [abort, setTimeout(() => abort.abort(), WAIT_MS)] as const;
  }

  private async poll(retryGuard = true): Promise<void> {
    const { poll, handlers, presence } = this.opts;
    if (!poll || this.closed) return;
    const [abort, deadline] = this.arm();
    try {
      const batch = await poll(this.lastId, POLL_LIMIT, abort.signal);
      if (this.closed) return;
      if (batch.snapshot_required) {
        this.finish("reset", this.step);
        return;
      }
      const now = Date.now();
      if (!this.polled || this.attempt > 0 || (presence && now >= this.presAt)) {
        this.presAt = now + PRESENCE_POLL_MS;
        handlers.connected?.();
      }
      this.polled = true;
      this.attempt = 0;
      handlers.state("live");
      for (const event of batch.events) {
        if (this.closed) return;
        this.lastId = event.cursor;
        handlers.event(event);
      }
      this.lastId = batch.cursor;
      if (!this.closed) this.timer = setTimeout(this.step, (batch.has_more ?? batch.events.length >= POLL_LIMIT) ? 0 : 1_000 + Math.random() * 500);
    } catch (error) {
      const code = errorCode(error);
      const reason = errorReason(error);
      const reset = code === "snapshot_required"
        || (this.opts.resetOnSelectorNotFound && code === "not_found" && isApiError(error) && error.status === 404);
      const guardStopped = retryGuard && code === "unavailable" && reason === undefined
        && isApiError(error) && error.status === 503 && error.retryable;
      this.finish(reset ? "reset" : code === "unauthorized" ? "unauthorized" : "retry", guardStopped ? () => void this.poll(false) : this.step);
    } finally {
      clearTimeout(deadline);
    }
  }

  private async connect(): Promise<void> {
    if (this.closed) return;
    const { handlers, token, board, path } = this.opts;
    if (!this.polled || this.attempt > 0) handlers.state(this.attempt === 0 ? "connecting" : "reconnecting");
    const [abort, deadline] = this.arm();
    const doFetch = this.opts.fetch ?? fetch;
    let finished: StreamEnd = "retry";
    try {
      const base = path ?? `/api/v1/events?board=${encodeURIComponent(board ?? "")}`;
      const url = this.opts.presence ? `${base}${base.includes("?") ? "&" : "?"}presence=1` : base;
      const response = await doFetch(url, {
        headers: {
          Authorization: `Bearer ${token}`,
          "Board-Protocol": PROTOCOL,
          "Last-Event-ID": this.lastId,
          Accept: "text/event-stream",
        },
        cache: "no-store",
        credentials: "omit",
        signal: abort.signal,
      });
      clearTimeout(deadline);
      if (this.closed) return;
      if (response.status === 401) {
        finished = "unauthorized";
      } else if (response.status === 410 || (response.status === 404 && this.opts.resetOnSelectorNotFound)) {
        finished = "reset";
      } else if (response.ok && response.body) {
        handlers.state("live");
        this.attempt = 0;
        this.sseFails = 0;
        handlers.connected?.();
        finished = await this.read(response.body);
      }
    } catch {
      clearTimeout(deadline);
    }
    if (finished === "retry" && this.opts.poll && !this.closed) {
      abort.abort();
      this.release();
      this.sseFails += 1;
      this.slotAt = Date.now() + Math.min(MAX_SLOT_WAIT, WAIT_MS * 2 ** (this.sseFails - 1));
      this.finish(finished, () => void this.poll());
      return;
    }
    this.finish(finished, () => void this.connect());
  }

  private finish(finished: StreamEnd, retry: () => void): void {
    if (this.closed) return;
    const { handlers } = this.opts;
    if (finished === "unauthorized") {
      this.close();
      handlers.state("offline");
      handlers.unauthorized();
      return;
    }
    if (finished === "reset") {
      this.close();
      handlers.reset();
      return;
    }
    this.attempt += 1;
    const min = this.opts.minDelay ?? 250;
    const max = this.opts.maxDelay ?? 10_000;
    const delay = Math.min(max, min * 2 ** Math.min(this.attempt - 1, 10));
    handlers.state(this.attempt > 4 ? "offline" : "reconnecting");
    this.timer = setTimeout(retry, delay * (0.75 + Math.random() * 0.5));
  }

  private async read(body: ReadableStream<Uint8Array>): Promise<"reset" | "retry"> {
    const reader = body.getReader();
    const parser = new SseParser();
    let idle = setTimeout(() => this.abort?.abort(), IDLE_MS);
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done || this.closed) return "retry";
        clearTimeout(idle);
        idle = setTimeout(() => this.abort?.abort(), IDLE_MS);
        for (const message of parser.feed(value)) {
          if (message.event === "reset") return "reset";
          // Presence is telemetry, not a durable event: its own path, and
          // never `lastId` (the parser repeats the last id on id-less frames).
          if (message.event === "presence") {
            const frame = presenceFrame(message.data);
            if (frame) this.opts.handlers.presence?.(frame);
            continue;
          }
          if (message.event === "presence_resync") {
            this.opts.handlers.connected?.();
            continue;
          }
          let envelope: E;
          try {
            envelope = JSON.parse(message.data) as E;
          } catch {
            continue;
          }
          if (message.id) this.lastId = message.id;
          this.opts.handlers.event(envelope);
        }
      }
    } finally {
      clearTimeout(idle);
      reader.releaseLock();
    }
  }
}

/** A presence frame's data, or null when it is not one (dropped, never thrown). */
export function presenceFrame(data: string): PresenceFrame | null {
  let value: unknown;
  try {
    value = JSON.parse(data);
  } catch {
    return null;
  }
  if (typeof value !== "object" || value === null) return null;
  const frame = value as Partial<PresenceFrame>;
  const agent = frame.agent;
  const rev = frame.presence_rev;
  if (typeof agent?.id !== "string" || typeof agent.name !== "string") return null;
  if (typeof frame.presence?.state !== "string") return null;
  if (typeof rev?.incarnation !== "string" || typeof rev.counter !== "number") return null;
  return frame as PresenceFrame;
}
