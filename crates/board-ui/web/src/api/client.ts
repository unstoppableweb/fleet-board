// HTTP/JSON client for boardd (ARCHITECTURE §4, §9). Framework-agnostic.
import { PATH_ATTACHMENTS, type Agent, type AttachmentWritten, type ErrorBody, type ErrorCode, type Manifest, type MethodName, type ParamsOf, type RequestMeta, type ResultOf, type Rpc, type UploadMeta, type Welcome } from "./types";
import { scanTokens } from "../linkToken";
import { here } from "../address";
import { replaceAddress } from "../egress";

export const PROTOCOL = "4";
const TOKEN_KEY = "board.token";

/** A failed API call: the server's error body, or a transport failure as `unavailable`. */
export class ApiError extends Error {
  readonly code: ErrorCode;
  readonly details: ErrorBody["details"];
  readonly retryable: boolean;
  /** HTTP status, 0 when the request never got a response. */
  readonly status: number;

  constructor(body: ErrorBody, status: number) {
    super(body.message);
    this.name = "ApiError";
    this.code = body.code;
    this.details = body.details;
    this.retryable = body.retryable;
    this.status = status;
  }

  get reason(): string | undefined {
    return this.details?.reason;
  }
}

export function isApiError(error: unknown): error is ApiError {
  return error instanceof ApiError;
}

/** An error's `code`, for an `ApiError` or any error-shaped value. */
export function errorCode(error: unknown): string | undefined {
  return isRecord(error) && typeof error.code === "string" ? error.code : undefined;
}

/** An error's `details.reason`, for an `ApiError` or any error-shaped value. */
export function errorReason(error: unknown): string | undefined {
  return isRecord(error) && isRecord(error.details) && typeof error.details.reason === "string" ? error.details.reason : undefined;
}

// The automatic retry of a read that the daemon stopped at its query budget.
// The unified view's pages (`get_unified_column`) and
// the member and agent reads that share the query read connections
// (`RETRY_BUSY_METHODS`) use it.
// - `query_busy` (the read waited for a read connection and never ran) and
//   the other retryable `unavailable` errors (for example a lost connection)
//   retry up to three times.
// - `query_budget` (the read used all of its time) retries one time at most:
//   the same read will probably stop again.
// - The jitter gives 50 % to 150 % of the base wait, so the tabs and views
//   that met the same busy daemon do not retry together.

/** The waits before the automatic retries of a busy read, in ms, before the jitter. */
const BUSY_RETRY_MS: readonly number[] = [250, 1000, 2500];
/** The wait before the one automatic retry of a read over its budget, in ms, before the jitter. */
const BUDGET_RETRY_MS = 1000;

/**
 * The reads that wait for the daemon's query read connections and time
 * budget: the member list and the board-sharing check of
 * the agent reads. `ApiClient.rpc` sends one of them again by itself after a
 * retryable `query_busy` or `query_budget` answer, so one busy answer never
 * empties a list or flashes an error.
 */
export const RETRY_BUSY_METHODS: ReadonlySet<MethodName> = new Set<MethodName>(["get_agent", "list_agents", "list_members"]);

/**
 * The wait in ms before automatic retry number `attempt` (0 for the first)
 * of a failed read, or undefined when the error goes to the caller (`random`
 * gives 0 to 1).
 */
export function autoRetryDelay(error: unknown, attempt: number, random: () => number = Math.random): number | undefined {
  if (errorCode(error) !== "unavailable" || !isRecord(error) || error.retryable !== true) return undefined;
  const base = errorReason(error) === "query_budget" ? (attempt === 0 ? BUDGET_RETRY_MS : undefined) : BUSY_RETRY_MS[attempt];
  return base === undefined ? undefined : Math.round(base * (0.5 + random()));
}

/** `autoRetryDelay` for a daemon answer stopped at its query budget only (`query_busy`, `query_budget`). */
export function queryStopRetryDelay(error: unknown, attempt: number, random: () => number = Math.random): number | undefined {
  const reason = errorReason(error);
  return reason === "query_busy" || reason === "query_budget" ? autoRetryDelay(error, attempt, random) : undefined;
}

/** Waits `ms`, or rejects with the signal's reason when it aborts first. */
function wait(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(signal.reason);
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", stop);
      resolve();
    }, ms);
    const stop = (): void => {
      clearTimeout(timer);
      reject(signal?.reason);
    };
    signal?.addEventListener("abort", stop, { once: true });
  });
}

/** A fresh idempotency key: printable ASCII, no spaces, at most 128 characters. */
export function newIdempotencyKey(): string {
  const c = globalThis.crypto;
  if (typeof c?.randomUUID === "function") return `ui-${c.randomUUID()}`;
  const bytes = new Uint8Array(16);
  c.getRandomValues(bytes);
  return `ui-${Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("")}`;
}

/**
 * The refusal of an upload over the daemon's per-file cap, before a byte is
 * sent: the same shape as the daemon's own (`invalid_request`,
 * `details.reason = "too_large"`, `details.limit`), so one message covers both.
 */
export function tooLarge(limit: number): ApiError {
  return new ApiError({ code: "invalid_request", message: "the file is too large", details: { reason: "too_large", limit }, retryable: false }, 0);
}

function storage(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** Runs one storage call; storage that throws (a SecurityError, a full quota) counts as none. */
function stored<T>(use: (store: Storage) => T, fallback: T): T {
  try {
    const store = storage();
    return store === null ? fallback : use(store);
  } catch {
    return fallback;
  }
}

/**
 * What the address carried as an access token: none, one token, or
 * "invalid" (more than one distinct token, a malformed escape, another
 * spelling of the key, or a token in the query, which `board web` never
 * writes: nothing is picked from such a link).
 */
export type LinkToken = { token: string } | "invalid" | null;

/**
 * Strips every `token=` parameter from the address bar, fragment and query,
 * in each spelling `linkToken.ts` recognises, so none lands in history or a
 * screenshot, without storing anything: the caller decides whether to adopt
 * it (`keepToken`), after the unsaved-changes prompt and the
 * ask-before-switch rule. Never throws.
 */
export function stripToken(): LinkToken {
  const hash = scanTokens(location.hash.slice(1));
  const query = scanTokens(location.search.slice(1));
  if (hash.found.length === 0 && query.found.length === 0) {
    // No sign-in token: the address is still cleaned of any token text that
    // a crafted link put in its path, search or route (G2-3), replaced, never
    // pushed (an entry from before the page loaded cannot be rewritten).
    const tail = location.search + location.hash;
    if (here(tail) !== location.href) replaceAddress(history.state, tail);
    return null;
  }
  // The entry keeps its state (App's history position): never a token in it.
  replaceAddress(history.state, (query.rest ? `?${query.rest}` : "") + (hash.rest ? `#${hash.rest}` : ""));
  if (query.found.length > 0 || hash.found.some((found) => !found.canonical || found.value === null)) return "invalid";
  const values = new Set(hash.found.map((found) => found.value));
  if (values.size !== 1) return "invalid";
  const [token] = values;
  return token ? { token } : null;
}

/**
 * Runs `write` (a read and a write of the stored token, together) under the
 * one same-origin Web Lock every tab's token writes take, so another tab's
 * write never falls between this one's read and write (PR #93 review run 3:
 * localStorage has no compare-and-set). Without Web Locks it runs at once.
 */
function underTokenLock(write: () => void): void {
  const locks = (globalThis as { navigator?: { locks?: LockManager } }).navigator?.locks;
  if (locks === undefined || typeof locks.request !== "function") {
    write();
    return;
  }
  void locks.request(TOKEN_LOCK, () => write()).catch(() => undefined);
}

/** The Web Lock every write of the stored token takes. */
const TOKEN_LOCK = "board.token";

/** What one of this tab's queued writes does: store a token, or remove a rejected one if it is still stored. */
type TokenEffect = { keep: string } | { drop: string };

/**
 * This tab's own writes queued on the lock, oldest first, each removed when
 * it lands (one lock grants in request order), so a read right after a write
 * sees it at once. A read applies them, in order, to what storage holds now:
 * a token another tab stores meanwhile stays visible unless a queued
 * `keepToken` will overwrite it, and a queued forget hides only its own
 * rejected token, so a link still asks before it replaces another tab's
 * token (PR #93 review run 5).
 */
const pending: TokenEffect[] = [];

/** Queues `write` on the token lock, with its `effect` in this tab's view until it lands. */
function pendingWrite(effect: TokenEffect, write: () => void): void {
  pending.push(effect);
  underTokenLock(() => {
    try {
      write();
    } finally {
      pending.shift();
    }
  });
}

/** Stores an adopted token in localStorage (scoped to this origin, so to this daemon's port); a no-op when storage is unusable. */
export function keepToken(token: string): void {
  pendingWrite({ keep: token }, () => stored((store) => store.setItem(TOKEN_KEY, token), undefined));
}

/**
 * Stores `token` only if storage holds nothing or still `expected` (what it
 * held when the caller decided), as one step under the token lock: a token
 * another tab stored meanwhile is never overwritten, and a token that is
 * already stored is not written again.
 * Nothing stored counts too (this tab's own forget of a rejected token may
 * land in between, and storing over nothing overwrites no one).
 */
export function keepTokenIf(expected: string | null, token: string): void {
  underTokenLock(() =>
    stored((store) => {
      const current = store.getItem(TOKEN_KEY) || null;
      if (current !== token && (current === null || current === expected)) store.setItem(TOKEN_KEY, token);
    }, undefined),
  );
}

/** The stored token, if any (none when storage is unusable). */
export function storedToken(): string | null {
  let value = stored((store) => store.getItem(TOKEN_KEY) || null, null);
  for (const effect of pending) {
    if ("keep" in effect) value = effect.keep;
    else if (value === effect.drop) value = null;
  }
  return value;
}

/**
 * Drops `rejected` from storage, only if it is still what is stored: another
 * tab may have stored a newer token since this one's session started.
 */
export function forgetToken(rejected: string): void {
  // This tab's view: the rejected token is gone if it is what we see stored.
  if (storedToken() !== rejected) {
    underTokenLock(() =>
      stored((store) => {
        if (store.getItem(TOKEN_KEY) === rejected) store.removeItem(TOKEN_KEY);
      }, undefined),
    );
    return;
  }
  pendingWrite({ drop: rejected }, () =>
    stored((store) => {
      if (store.getItem(TOKEN_KEY) === rejected) store.removeItem(TOKEN_KEY);
    }, undefined),
  );
}

/**
 * At most the first `maxBytes` of a response body, typed like the response:
 * reading stops, and the rest of the stream is cancelled, once that many
 * bytes have arrived, so a preview never fetches a whole large file.
 */
async function readHead(response: Response, body: ReadableStream<Uint8Array>, maxBytes: number): Promise<Blob> {
  const reader = body.getReader();
  const parts: Uint8Array[] = [];
  let read = 0;
  try {
    while (read < maxBytes) {
      const { done, value } = await reader.read();
      if (done) break;
      const part = value.byteLength > maxBytes - read ? value.subarray(0, maxBytes - read) : value;
      parts.push(part);
      read += part.byteLength;
    }
  } finally {
    void reader.cancel().catch(() => undefined);
  }
  return new Blob(parts as BlobPart[], { type: response.headers.get("Content-Type") ?? "" });
}

export class ApiClient {
  readonly token: string;
  /** The human agent this token signs in as, once `hello` has answered. */
  agent: Agent | null = null;
  /** Called once per 401 so the app can show the "new link" page. */
  onUnauthorized: (() => void) | null = null;
  /**
   * Called once per 403: the agent is known but may not do this. `reason` is
   * the error's `details.reason` (`admin_required`: only a board admin may).
   */
  onForbidden: ((reason: string | undefined) => void) | null = null;
  /** Called whenever one of this token's event streams connects (the first time and on each reconnect). */
  onStreamConnected: (() => void) | null = null;
  /** What the daemon offers, once `hello` has answered. */
  manifest: Manifest | null = null;
  /**
   * Called with every response's `X-Board-Unread` count and the number the
   * request had in send order (see `sent`), so a caller can drop a count
   * older than what it learned since.
   */
  onUnread: ((count: number, request: number) => void) | null = null;
  private sentCount = 0;

  constructor(token: string) {
    this.token = token;
  }

  /** Requests sent so far; a request's number is this value right after it was sent. */
  get sent(): number {
    return this.sentCount;
  }

  /** Every request's headers; `Board-Client: web` names this client (its writes record `surface: web`). */
  headers(extra?: Record<string, string>): Record<string, string> {
    return { Authorization: `Bearer ${this.token}`, "Board-Protocol": PROTOCOL, "Board-Client": "web", ...extra };
  }

  async hello(signal?: AbortSignal): Promise<Welcome> {
    const welcome = await this.request<Welcome>("/api/v1/hello", { method: "GET", headers: this.headers(), signal }, false);
    this.agent = welcome.agent ?? null;
    this.manifest = welcome.manifest ?? null;
    return welcome;
  }

  /**
   * Sends one RPC. A read in `RETRY_BUSY_METHODS` that the daemon stopped at
   * its query budget is sent again after a jittered wait
   * (`queryStopRetryDelay`); the caller sees only the last answer.
   */
  readonly rpc: Rpc = async <M extends MethodName>(method: M, params: ParamsOf<M>, signal?: AbortSignal, meta?: RequestMeta): Promise<ResultOf<M>> => {
    const body = JSON.stringify(meta === undefined ? { method, params } : { method, params, meta });
    const readUnread = method !== "inbox_after" && method !== "events_after";
    const once = (): Promise<ResultOf<M>> =>
      this.request<ResultOf<M>>("/api/v1/rpc", { method: "POST", headers: this.headers({ "Content-Type": "application/json" }), body, signal }, true, readUnread);
    if (!RETRY_BUSY_METHODS.has(method)) return once();
    for (let attempt = 0; ; attempt += 1) {
      try {
        return await once();
      } catch (error) {
        const delay = queryStopRetryDelay(error, attempt);
        if (delay === undefined) throw error;
        await wait(delay, signal);
      }
    }
  };

  /** The daemon's per-file cap (manifest `limits`), when it announced one. */
  get attachmentMaxBytes(): number | undefined {
    const limit = this.manifest?.limits?.attachment_max_bytes;
    return typeof limit === "number" && Number.isFinite(limit) && limit > 0 ? limit : undefined;
  }

  /**
   * Uploads one file (`PUT /api/v1/attachments`, the raw bytes as the body)
   * with the bearer and protocol headers and the upload route's `X-Board-*`
   * headers: the name percent-encoded, the file's own type unless one is
   * given, and an idempotency key per upload (a fresh one unless given). A
   * file over the manifest's `attachment_max_bytes` is refused here, before
   * a byte is sent, with the daemon's own `too_large` shape.
   */
  uploadAttachment(meta: UploadMeta, file: Blob, signal?: AbortSignal): Promise<AttachmentWritten> {
    const limit = this.attachmentMaxBytes;
    if (limit !== undefined && file.size > limit) return Promise.reject(tooLarge(limit));
    const extra: Record<string, string> = {
      "X-Board-Item": meta.item,
      "X-Board-Attachment-Name": encodeURIComponent(meta.name),
      "X-Board-Idempotency-Key": meta.idempotency_key ?? newIdempotencyKey(),
    };
    if (meta.comment !== undefined) extra["X-Board-Comment"] = meta.comment;
    const type = meta.content_type ?? file.type;
    if (type) extra["Content-Type"] = type;
    if (meta.if_owner !== undefined) extra["X-Board-If-Owner"] = meta.if_owner ?? "none";
    return this.request<AttachmentWritten>(PATH_ATTACHMENTS, { method: "PUT", headers: this.headers(extra), body: file, signal }, true);
  }

  /**
   * Downloads an attachment's bytes with the bearer header (never a token in
   * a URL); the caller makes an object URL of the Blob and revokes it.
   */
  async downloadAttachment(id: string, signal?: AbortSignal, maxBytes?: number): Promise<Blob> {
    const response = await this.send(`${PATH_ATTACHMENTS}/${encodeURIComponent(id)}/content`, { method: "GET", headers: this.headers(), signal });
    if (response.ok) {
      try {
        if (maxBytes !== undefined && response.body !== null) return await readHead(response, response.body, maxBytes);
        return await response.blob();
      } catch (error) {
        throw unreachable(error);
      }
    }
    throw this.failure(response, await readJson(response));
  }

  private async send(path: string, init: RequestInit, readUnread = true): Promise<Response> {
    this.sentCount += 1;
    const number = this.sentCount;
    let response: Response;
    try {
      response = await fetch(path, { ...init, cache: "no-store", credentials: "omit" });
    } catch (error) {
      throw unreachable(error);
    }
    const unread = response.headers?.get("X-Board-Unread");
    if (readUnread && unread != null && /^\d+$/.test(unread)) this.onUnread?.(Number(unread), number);
    return response;
  }

  private async request<T>(path: string, init: RequestInit, envelope: boolean, readUnread = true): Promise<T> {
    const response = await this.send(path, init, readUnread);
    const body = await readJson(response);
    if (envelope && isRecord(body) && body.ok === true) return body.result as T;
    if (!envelope && response.ok && body !== null) return body as T;
    throw this.failure(response, body);
  }

  /**
   * The server's error body, or the HTTP status when there is none. A 401 or
   * 403 (with its `details.reason`) is reported to the app here, for RPCs,
   * uploads and downloads alike.
   */
  private failure(response: Response, body: unknown): ApiError {
    const error = isRecord(body) && isRecord(body.error) ? body.error : null;
    if (response.status === 401) this.onUnauthorized?.();
    else if (response.status === 403) {
      const reason = isRecord(error?.details) && typeof error.details.reason === "string" ? error.details.reason : undefined;
      this.onForbidden?.(reason);
    }
    return new ApiError(
      {
        code: (typeof error?.code === "string" ? error.code : "unknown") as ErrorCode,
        message: typeof error?.message === "string" ? error.message : `HTTP ${response.status}`,
        details: isRecord(error?.details) ? (error.details as ErrorBody["details"]) : undefined,
        retryable: error?.retryable === true,
      },
      response.status,
    );
  }
}

function unreachable(error: unknown): ApiError {
  return new ApiError({ code: "unavailable", message: `daemon unreachable: ${String(error)}`, retryable: true }, 0);
}

async function readJson(response: Response): Promise<unknown> {
  try {
    return await response.json();
  } catch {
    return null;
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}
