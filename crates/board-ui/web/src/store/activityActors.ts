import { createSignal, type Accessor, type Setter } from "solid-js";
import type { Agent, Rpc } from "../api/types";

const CONCURRENT_READS = 4;
const MAX_VERIFIED_NAMES = 5_000;
export const ACTOR_REFRESH_MS = 60_000;

interface VerifiedName {
  display: string | undefined;
  at: number;
}

// A verified name, including a cleared display name, can seed the next drawer.
const verifiedNames = new WeakMap<Rpc, Map<string, VerifiedName>>();

interface ActorName {
  read: Accessor<string | undefined>;
  write: Setter<string | undefined>;
  users: number;
}

/** One name signal per actor, shared by their mounted activity rows. */
export class ActivityActors {
  private readonly names = new Map<string, ActorName>();
  private readonly queued = new Set<string>();
  private readonly inFlight = new Map<string, AbortController>();
  private readonly verified: Map<string, VerifiedName>;
  private active = true;
  private disposed = false;
  private pumpScheduled = false;
  private timer?: ReturnType<typeof setInterval>;

  constructor(private readonly rpc: Rpc, private readonly known: (id: string) => Agent | undefined) {
    this.verified = verifiedNames.get(rpc) ?? new Map();
    verifiedNames.set(rpc, this.verified);
  }

  watch(id: string): Accessor<string | undefined> {
    let name = this.names.get(id);
    if (!name) {
      const verified = this.verified.get(id);
      const [read, write] = createSignal(verified ? verified.display : this.known(id)?.display_name);
      name = { read, write, users: 0 };
      this.names.set(id, name);
      if (!verified || Date.now() - verified.at >= ACTOR_REFRESH_MS) this.queued.add(id);
      this.startTimer();
      this.pump();
    }
    name.users += 1;
    return name.read;
  }

  unwatch(id: string): void {
    const name = this.names.get(id);
    if (!name) return;
    name.users -= 1;
    if (name.users !== 0) return;
    this.names.delete(id);
    this.queued.delete(id);
    const request = this.inFlight.get(id);
    this.inFlight.delete(id);
    request?.abort();
    if (this.names.size === 0) this.stopTimer();
    this.schedulePump();
  }

  setActive(active: boolean): void {
    if (this.disposed || this.active === active) return;
    this.active = active;
    if (!active) {
      this.stopTimer();
      for (const [id, request] of this.inFlight) {
        this.queued.add(id);
        request.abort();
      }
      this.inFlight.clear();
      return;
    }
    const now = Date.now();
    for (const [id, name] of this.names) {
      const verified = this.verified.get(id);
      if (!verified || now - verified.at >= ACTOR_REFRESH_MS) this.queued.add(id);
      else name.write(verified.display);
    }
    this.startTimer();
    this.pump();
  }

  dispose(): void {
    this.setActive(false);
    this.disposed = true;
    this.names.clear();
    this.queued.clear();
  }

  private startTimer(): void {
    if (!this.active || this.names.size === 0) return;
    // Profile changes are global events, outside the board stream.
    this.timer ??= setInterval(() => {
      for (const id of this.names.keys()) {
        if (!this.inFlight.has(id)) this.queued.add(id);
      }
      this.pump();
    }, ACTOR_REFRESH_MS);
  }

  private stopTimer(): void {
    clearInterval(this.timer);
    this.timer = undefined;
  }

  private schedulePump(): void {
    if (!this.active || this.pumpScheduled) return;
    this.pumpScheduled = true;
    queueMicrotask(() => {
      this.pumpScheduled = false;
      this.pump();
    });
  }

  private pump(): void {
    if (!this.active) return;
    for (const id of this.queued) {
      if (this.inFlight.size >= CONCURRENT_READS) break;
      this.queued.delete(id);
      const request = new AbortController();
      this.inFlight.set(id, request);
      void this.read(id, request);
    }
  }

  private async read(id: string, request: AbortController): Promise<void> {
    try {
      const { agent } = await this.rpc("get_agent", { agent: id }, request.signal);
      if (request.signal.aborted) return;
      const display = agent.display_name;
      this.verified.delete(id);
      this.verified.set(id, { display, at: Date.now() });
      if (this.verified.size > MAX_VERIFIED_NAMES) {
        const oldest = this.verified.keys().next();
        if (!oldest.done) this.verified.delete(oldest.value);
      }
      this.names.get(id)?.write(display);
    } catch {
      // Leave the last value in place. A later refresh can retry.
    } finally {
      // Cancellation already freed this slot, possibly for a new read of the same actor.
      if (this.inFlight.get(id) === request) {
        this.inFlight.delete(id);
        this.pump();
      }
    }
  }
}
