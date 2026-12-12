// Which token the tab is using, and whether the daemon accepted it.
// Framework-agnostic so the rules are unit-tested: a newer token supersedes
// the older one completely, and nothing an older client reports (a late 401,
// a late hello) can change the newer session.
//
// Who the token signs in as (`identity`) comes from `hello`. A hello that
// fails for another reason than a 401 (the daemon restarting, say) leaves
// the tab usable but not yet signed in: it is "reconnecting", and hello is
// retried with backoff, and at once on `recheck()` (a stream reconnecting,
// the window regaining focus). The answer that heals it reports the session
// again, so the views remount signed in, without a reload.

import { WAITING_FEATURE, WAITING_ORDER_FEATURE } from "./api/types";

export type SessionState = "checking" | "ready" | "unauthorized";

/**
 * Who a ready session is signed in as: `signed-in` (hello named an agent),
 * `signed-out` (hello answered without one) or `reconnecting` (hello has not
 * answered yet; it is being retried).
 */
export type Identity = "signed-in" | "signed-out" | "reconnecting";

export interface SessionClient {
  /** Resolves with the daemon's welcome; its `agent` is who the token signs in as. */
  hello(): Promise<{ agent?: unknown }>;
  /** Called by the client on any 401 it receives. */
  onUnauthorized: (() => void) | null;
}

/** Delays between hello retries, in ms; the last one repeats. */
export const HELLO_RETRY_MS: readonly number[] = [1000, 2000, 4000, 8000, 15000, 30000];

function isUnauthorized(error: unknown): boolean {
  return typeof error === "object" && error !== null && (error as { code?: unknown }).code === "unauthorized";
}

export class SessionManager<C extends SessionClient> {
  private current: C | null = null;
  private currentState: SessionState = "unauthorized";
  private currentIdentity: Identity = "reconnecting";
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private retries = 0;
  private asking = false;

  constructor(
    private readonly create: (token: string) => C,
    /** Called on every change of client, state or identity. */
    private readonly changed: (client: C | null, state: SessionState) => void,
    /** Drops the rejected client's token from storage (if it is still the stored one). */
    private readonly forget: (rejected: C) => void,
  ) {}

  get client(): C | null {
    return this.current;
  }

  get state(): SessionState {
    return this.currentState;
  }

  /** Who the current session is signed in as; meaningful once it is ready. */
  get identity(): Identity {
    return this.currentIdentity;
  }

  /** Starts a session for `token` (no-op for null), superseding any other. */
  adopt(token: string | null): void {
    if (token === null) return;
    this.stopRetrying();
    const client = this.create(token);
    client.onUnauthorized = this.unauthorizedFor(client);
    this.current = client;
    this.currentIdentity = "reconnecting";
    this.set("checking");
    this.ask(client);
  }

  /**
   * Asks hello again now when the session is still reconnecting (a stream
   * reconnected, the window regained focus); a no-op otherwise, or while
   * a hello is already on its way.
   */
  recheck(): void {
    const client = this.current;
    if (client === null || this.currentState !== "ready" || this.currentIdentity !== "reconnecting" || this.asking) return;
    clearTimeout(this.retryTimer);
    this.ask(client);
  }

  /** Stops retrying (the app is going away). */
  dispose(): void {
    this.stopRetrying();
  }

  /**
   * The 401 handler for views rendered with `client`: it ends the session
   * only while `client` is still the current one.
   */
  unauthorizedFor(client: C): () => void {
    return () => {
      if (this.current !== client) return;
      this.stopRetrying();
      this.forget(client);
      this.current = null;
      this.set("unauthorized");
    };
  }

  private ask(client: C): void {
    this.asking = true;
    client.hello().then(
      (welcome) => {
        if (this.current !== client) return;
        this.asking = false;
        this.stopRetrying();
        this.currentIdentity = welcome?.agent ? "signed-in" : "signed-out";
        this.set("ready");
      },
      (error: unknown) => {
        if (this.current !== client) return;
        this.asking = false;
        if (isUnauthorized(error)) {
          this.unauthorizedFor(client)();
          return;
        }
        // Anything else (daemon briefly down): the views show and retry their
        // own errors, and hello is asked again until it answers.
        const delay = HELLO_RETRY_MS[Math.min(this.retries, HELLO_RETRY_MS.length - 1)];
        this.retries += 1;
        this.retryTimer = setTimeout(() => this.recheck(), delay);
        if (this.currentState !== "ready") this.set("ready");
      },
    );
  }

  private stopRetrying(): void {
    clearTimeout(this.retryTimer);
    this.retryTimer = undefined;
    this.retries = 0;
    this.asking = false;
  }

  private set(state: SessionState): void {
    this.currentState = state;
    this.changed(this.current, state);
  }
}

/**
 * The header's "Waiting on you" entry: `live` when signed in on a daemon
 * with `item.waiting`; `disabled` (visible, explaining why) when not signed
 * in and the daemon has it, or is not known yet; `hidden` when the daemon
 * has no `item.waiting`. The item panel's "Waiting on" section follows it:
 * read-only when `disabled`. The full view also requires ordered queries.
 */
export function waitingEntry(identity: Identity, features: readonly string[] | null, ordered = false): "live" | "disabled" | "hidden" {
  if (features !== null && (!features.includes(WAITING_FEATURE) || (ordered && !features.includes(WAITING_ORDER_FEATURE)))) return "hidden";
  if (identity === "signed-in") return features === null ? "hidden" : "live";
  return "disabled";
}
