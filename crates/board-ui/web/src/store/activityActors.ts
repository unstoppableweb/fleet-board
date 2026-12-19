import { batch, createSignal, type Accessor, type Setter } from "solid-js";
import type { Agent, Rpc } from "../api/types";

const CONCURRENT_READS = 4;
export const ACTOR_REFRESH_MS = 60_000;

interface ActorName {
  read: Accessor<string | undefined>;
  write: Setter<string | undefined>;
  users: number;
  pending: boolean;
}

/** One name signal per actor, shared by their mounted activity rows. */
export class ActivityActors {
  private readonly names = new Map<string, ActorName>();
  private readonly queued = new Map<string, ActorName>();
  private readonly seeds = new WeakSet<Agent>();
  private readonly abort = new AbortController();
  private reading = false;
  private timer?: ReturnType<typeof setInterval>;

  constructor(private readonly rpc: Rpc, private readonly known: (id: string) => Agent | undefined) {}

  watch(id: string): Accessor<string | undefined> {
    let name = this.names.get(id);
    if (!name) {
      const known = this.known(id);
      const seed = known && !this.seeds.has(known) ? known : undefined;
      const [read, write] = createSignal(seed?.display_name);
      name = { read, write, users: 0, pending: false };
      this.names.set(id, name);
      if (seed) this.seeds.add(seed);
      else this.enqueue(id, name);
      // Profile changes are global events, outside the board stream.
      this.timer ??= setInterval(() => {
        for (const [id, name] of this.names) this.enqueue(id, name);
      }, ACTOR_REFRESH_MS);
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
    if (this.names.size === 0) {
      clearInterval(this.timer);
      this.timer = undefined;
    }
  }

  dispose(): void {
    this.abort.abort();
    clearInterval(this.timer);
    this.names.clear();
    this.queued.clear();
  }

  private enqueue(id: string, name: ActorName): void {
    if (name.pending) return;
    name.pending = true;
    this.queued.set(id, name);
    if (!this.reading) void this.drain();
  }

  private async drain(): Promise<void> {
    this.reading = true;
    // Let rows mounted together share a batch.
    await Promise.resolve();
    const signal = this.abort.signal;
    while (!signal.aborted && this.queued.size > 0) {
      const reads = [];
      for (const [id, name] of this.queued) {
        this.queued.delete(id);
        reads.push(this.rpc("get_agent", { agent: id }, signal).then(
          ({ agent }) => ({ id, name, agent }),
          () => ({ id, name, agent: undefined }),
        ));
        if (reads.length === CONCURRENT_READS) break;
      }
      const results = await Promise.all(reads);
      if (signal.aborted) break;
      batch(() => {
        for (const { id, name, agent } of results) {
          if (this.names.get(id) !== name) continue;
          name.pending = false;
          if (agent) name.write(agent.display_name);
        }
      });
    }
    this.reading = false;
  }
}
