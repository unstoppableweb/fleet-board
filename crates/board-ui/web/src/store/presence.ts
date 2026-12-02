// The session's presence cache (phase 14 of the orchestrator-gaps plan,
// "Contract decisions (after plan review)" R7): who is active, keyed by agent
// id, from `get_presence` snapshots and the streams' ephemeral `presence`
// frames. Framework-agnostic and unit-tested.
//
// Rules:
// - Each entry keeps the rev it is known as of. Within one daemon incarnation
//   a higher counter wins; a rev of another incarnation is not comparable, so
//   seeing one re-snapshots every known id.
// - A snapshot comes before live frames: frames are held while one is in
//   flight and applied (by rev) once every batch of it has answered.
// - `resync` (a reset, a reconnect, a lagged stream) re-snapshots every known
//   id; frames held from before it are covered by the snapshot and dropped.
// - Presence embedded in a read (a card's owner, a member row, a list_agents
//   row) is a hint without a rev: it only seeds an id the cache does not know
//   and never overwrites an entry. An unversioned seed is immediately
//   hydrated with get_presence; any rev'd value replaces it.
// - Ids the cache has no entry for are hydrated with `get_presence` in
//   batches of at most 200 distinct ids, coalesced, one request per id at a
//   time.
import type { AgentId, AgentRef, Presence, PresenceFrame, PresenceRev, PresenceResult, Rpc } from "../api/types";

/** `get_presence` takes at most this many ids. */
export const PRESENCE_BATCH = 200;
/** Frames held while a snapshot is in flight; past it they are dropped and another snapshot follows. */
export const HELD_FRAMES = 2000;
/** Entries kept for agents no view asked about (global frames); past it such frames are not stored. */
export const MAX_ENTRIES = 20_000;
const RETRY_MIN = 1000;
const RETRY_MAX = 30_000;

interface Entry {
  presence: Presence;
  /** Null for a seed from a read: any rev'd value replaces it. */
  rev: PresenceRev | null;
}

export interface PresenceCacheOptions {
  /** Runs a coalesced flush later (default `setTimeout(…, 0)`); tests flush by hand. */
  schedule?: (run: () => void) => void;
  /** Schedules a retry after a failed request (default `setTimeout`). */
  retry?: (run: () => void, ms: number) => void;
}

/** Whether `rev` is newer than the entry's (same incarnation), or the entry cannot be compared with it. */
function supersedes(entry: Entry | undefined, rev: PresenceRev, inclusive: boolean): boolean {
  if (entry === undefined || entry.rev === null || entry.rev.incarnation !== rev.incarnation) return true;
  return inclusive ? rev.counter >= entry.rev.counter : rev.counter > entry.rev.counter;
}

export class PresenceCache {
  private readonly entries = new Map<AgentId, Entry>();
  /** Ids a view asked about (`want`, `seed`): a resync re-reads these. */
  private readonly wanted = new Set<AgentId>();
  /** Ids `get_presence` omitted (unknown agents): not asked again until a resync. */
  private readonly missing = new Set<AgentId>();
  /** Ids waiting for the next flush. */
  private readonly queue = new Set<AgentId>();
  /** Ids asked in the current epoch and not answered yet. */
  private readonly inflight = new Set<AgentId>();
  private readonly listeners = new Set<(ids: ReadonlySet<AgentId>) => void>();
  private held: PresenceFrame[] = [];
  private incarnationId: string | null = null;
  /** Bumped by every resync; answers from older epochs apply by rev only. */
  private epoch = 0;
  /** A snapshot is in flight: frames are held until it settles. */
  private syncing = false;
  /** A snapshot has settled at least once since the cache started. */
  private synced = false;
  /** Frames were dropped while syncing: another snapshot follows this one. */
  private resyncAfter = false;
  /** An answer of the current epoch has set the incarnation. */
  private answeredThisEpoch = false;
  private scheduled = false;
  private retryDelay = RETRY_MIN;
  private retrying = false;
  private disposed = false;
  private readonly schedule: (run: () => void) => void;
  private readonly retry: (run: () => void, ms: number) => void;

  constructor(
    private readonly rpc: Rpc,
    options: PresenceCacheOptions = {},
  ) {
    this.schedule = options.schedule ?? ((run) => void setTimeout(run, 0));
    this.retry = options.retry ?? ((run, ms) => void setTimeout(run, ms));
  }

  /** The agent's presence as the cache knows it, if at all. */
  get(id: AgentId): Presence | undefined {
    return this.entries.get(id)?.presence;
  }

  /** The rev an entry is known as of: null for a seed, undefined when unknown. */
  revOf(id: AgentId): PresenceRev | null | undefined {
    return this.entries.get(id)?.rev;
  }

  /** The daemon incarnation of the last snapshot, null before one. */
  get incarnation(): string | null {
    return this.incarnationId;
  }

  /** Whether a snapshot is in flight (frames are being held). */
  get isSyncing(): boolean {
    return this.syncing;
  }

  /** Called with the ids whose presence changed. Returns the unsubscribe. */
  subscribe(listener: (ids: ReadonlySet<AgentId>) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Ids a view shows: those without a revision are hydrated. */
  want(ids: Iterable<AgentId>): void {
    let queued = false;
    for (const id of ids) {
      this.wanted.add(id);
      if (this.missing.has(id) || this.inflight.has(id) || this.queue.has(id)) continue;
      const entry = this.entries.get(id);
      if (entry !== undefined && entry.rev !== null) continue;
      this.queue.add(id);
      queued = true;
    }
    if (queued) this.later();
  }

  /**
   * Presence carried by a read (a card's owner, a member or agent row): seeds
   * an id the cache does not know yet and never overwrites one. The unversioned
   * seed is immediately hydrated. An event's or a card's presence never
   * replaces what the cache holds.
   */
  seed(refs: Iterable<Pick<AgentRef, "id" | "presence">>): void {
    const changed = new Set<AgentId>();
    const ids: AgentId[] = [];
    for (const ref of refs) {
      ids.push(ref.id);
      if (ref.presence === undefined || this.entries.has(ref.id) || this.missing.has(ref.id)) continue;
      if (typeof ref.presence.state !== "string") continue;
      this.entries.set(ref.id, { presence: ref.presence, rev: null });
      changed.add(ref.id);
    }
    this.emit(changed);
    this.want(ids);
  }

  /** A live `presence` frame. */
  frame(frame: PresenceFrame): void {
    if (this.disposed) return;
    if (!this.synced || this.syncing) {
      if (this.held.length >= HELD_FRAMES) {
        this.held = [];
        this.resyncAfter = true;
      } else {
        this.held.push(frame);
      }
      return;
    }
    const rev = frame.presence_rev;
    if (this.incarnationId === null) this.incarnationId = rev.incarnation;
    if (rev.incarnation !== this.incarnationId) {
      if (this.entries.size === 0) {
        this.adopt(rev.incarnation);
      } else {
        // A new daemon: nothing held is comparable with it.
        this.resync();
        this.held.push(frame);
        return;
      }
    }
    this.emit(this.applyFrame(frame, new Set()));
  }

  /**
   * Re-snapshots every known id: after a stream reset, a reconnect (every
   * accepted connection, the first included) or a lagged stream. Frames held
   * so far are covered by the snapshot and dropped.
   */
  resync(): void {
    if (this.disposed) return;
    this.epoch += 1;
    this.syncing = true;
    this.resyncAfter = false;
    this.held = [];
    this.answeredThisEpoch = false;
    // Entries no view asked about came from global frames: frames learn them again.
    for (const id of this.entries.keys()) if (!this.wanted.has(id)) this.entries.delete(id);
    for (const id of this.wanted) this.queue.add(id);
    this.missing.clear();
    this.inflight.clear();
    this.later();
  }

  /** Sends what is queued now (normally run by the scheduler). */
  flush(): void {
    this.scheduled = false;
    if (this.disposed) return;
    const ids = [...this.queue];
    this.queue.clear();
    for (let at = 0; at < ids.length; at += PRESENCE_BATCH) this.send(ids.slice(at, at + PRESENCE_BATCH));
    this.settle();
  }

  dispose(): void {
    this.disposed = true;
    this.listeners.clear();
    this.queue.clear();
    this.held = [];
  }

  private later(): void {
    if (this.scheduled || this.disposed) return;
    this.scheduled = true;
    this.schedule(() => this.flush());
  }

  private send(ids: AgentId[]): void {
    const epoch = this.epoch;
    for (const id of ids) this.inflight.add(id);
    this.rpc("get_presence", { agents: ids }).then(
      (result) => {
        if (this.disposed) return;
        this.retryDelay = RETRY_MIN;
        this.answer(result, ids, epoch);
        this.settle();
      },
      (error: unknown) => {
        if (this.disposed) return;
        const code = typeof error === "object" && error !== null ? (error as { code?: unknown }).code : undefined;
        if (code === "unauthorized") return;
        if (epoch === this.epoch) for (const id of ids) this.inflight.delete(id);
        if (code === "invalid_request" || code === "not_found") {
          // Not retryable: these ids are not asked again until a resync.
          if (epoch === this.epoch) for (const id of ids) this.missing.add(id);
          this.settle();
          return;
        }
        if (epoch === this.epoch) for (const id of ids) this.queue.add(id);
        this.scheduleRetry();
      },
    );
  }

  private scheduleRetry(): void {
    if (this.retrying) return;
    this.retrying = true;
    const delay = this.retryDelay;
    this.retryDelay = Math.min(RETRY_MAX, this.retryDelay * 2);
    this.retry(() => {
      this.retrying = false;
      if (!this.disposed) this.flush();
    }, delay);
  }

  private answer(result: PresenceResult, asked: AgentId[], epoch: number): void {
    const rev = result.presence_rev;
    const current = epoch === this.epoch;
    const changed = new Set<AgentId>();
    if (current) {
      for (const id of asked) this.inflight.delete(id);
      this.answeredThisEpoch = true;
    }
    if (this.incarnationId !== null && rev.incarnation !== this.incarnationId) {
      // An older epoch's answer from another daemon says nothing about this one.
      if (!current) return;
      this.adopt(rev.incarnation, new Set(asked));
      // A hydration answer revealed a restart: every other entry is stale.
      if (!this.syncing) this.resync();
    } else {
      this.incarnationId = rev.incarnation;
    }
    const answered = new Set<AgentId>();
    for (const item of result.items) {
      answered.add(item.agent);
      this.missing.delete(item.agent);
      const entry = this.entries.get(item.agent);
      // A snapshot at the same counter as a frame describes the same state.
      if (!supersedes(entry, rev, true)) continue;
      this.entries.set(item.agent, { presence: item.presence, rev });
      changed.add(item.agent);
    }
    if (current) {
      for (const id of asked) {
        if (answered.has(id)) continue;
        this.missing.add(id);
        if (this.entries.delete(id)) changed.add(id);
      }
    }
    this.emit(changed);
  }

  /** A new incarnation: entries of the old one keep their value for display but lose their rev. */
  private adopt(incarnation: string, answering: ReadonlySet<AgentId> = new Set()): void {
    this.incarnationId = incarnation;
    for (const [id, entry] of this.entries) {
      if (entry.rev !== null && entry.rev.incarnation !== incarnation) {
        entry.rev = null;
        if (!this.inflight.has(id) && !answering.has(id)) this.queue.add(id);
      }
    }
    if (this.queue.size > 0) this.later();
  }

  /** Ends a snapshot once every batch of its epoch has answered, then applies the held frames. */
  private settle(): void {
    if (!this.syncing || this.queue.size > 0 || this.inflight.size > 0) return;
    this.syncing = false;
    this.synced = true;
    if (this.resyncAfter) {
      this.resync();
      return;
    }
    const held = this.held;
    this.held = [];
    const changed = new Set<AgentId>();
    // A snapshot that asked nothing learned no incarnation: the stream's frames tell it.
    const first = held[0];
    if (!this.answeredThisEpoch && first !== undefined && first.presence_rev.incarnation !== this.incarnationId) this.adopt(first.presence_rev.incarnation);
    for (const frame of held) {
      const incarnation = frame.presence_rev.incarnation;
      if (incarnation !== this.incarnationId) {
        this.emit(changed);
        this.resync();
        return;
      }
      this.applyFrame(frame, changed);
    }
    this.emit(changed);
  }

  private applyFrame(frame: PresenceFrame, changed: Set<AgentId>): Set<AgentId> {
    const id = frame.agent.id;
    const entry = this.entries.get(id);
    if (!supersedes(entry, frame.presence_rev, false)) return changed;
    if (entry === undefined && this.entries.size >= MAX_ENTRIES) return changed;
    this.missing.delete(id);
    this.entries.set(id, { presence: frame.presence, rev: frame.presence_rev });
    changed.add(id);
    return changed;
  }

  private emit(changed: ReadonlySet<AgentId>): void {
    if (changed.size === 0) return;
    for (const listener of this.listeners) listener(changed);
  }
}

/** Active first, then the rest; ties by name (case-insensitive), then id. */
export function byPresence<T extends { id: AgentId; name: string }>(rows: readonly T[], presence: (id: AgentId) => Presence | undefined): T[] {
  const rank = (row: T): number => (presence(row.id)?.state === "active" ? 0 : 1);
  return [...rows].sort((a, b) => {
    const r = rank(a) - rank(b);
    if (r !== 0) return r;
    const an = a.name.toLowerCase();
    const bn = b.name.toLowerCase();
    if (an !== bn) return an < bn ? -1 : 1;
    return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
  });
}
