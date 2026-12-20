import { errorCode, newIdempotencyKey } from "../api/client";
import type { InboxEventEnvelope, ItemId, Rpc } from "../api/types";

interface Feed {
  onEvent(listener: (event: InboxEventEnvelope) => void): () => void;
  onReset(listener: () => void): () => void;
  controller: { onReloaded(listener: () => void): () => void };
}

export interface Star {
  value?: boolean;
  busy?: boolean;
  failed?: boolean;
  writeFailed?: boolean;
}

type Listener = (star: Star) => void;
interface Active {
  listeners: Set<Listener>;
  state: Star;
}

function publish(record: Active, state: Star): void {
  record.state = state;
  for (const listener of record.listeners) listener(state);
}

export class Favorites {
  readonly #active = new Map<ItemId, Active>();
  readonly #pending = new Set<ItemId>();
  readonly #views = new Set<(ready: boolean) => void>();
  readonly #disconnect: (() => void)[];
  #paused = false;
  #disposed = false;
  #queued = false;
  #generation = 0;

  constructor(feed: Feed, private readonly rpc: Rpc, private readonly unauthorized: () => void) {
    this.#disconnect = [
      feed.onEvent((event) => { if (event.kind === "favorites_changed") this.invalidate(); }),
      feed.onReset(() => this.reset()),
      feed.controller.onReloaded(() => {
        this.#paused = false;
        this.invalidate();
      }),
    ];
  }

  observe(listener: (ready: boolean) => void): () => void {
    this.#views.add(listener);
    listener(this.#ready);
    return () => this.#views.delete(listener);
  }

  get #ready(): boolean {
    return !this.#disposed && !this.#paused && !this.#pending.size;
  }

  #notify(ready: boolean): void {
    for (const listener of this.#views) listener(ready);
  }

  watch(item: ItemId, listener: Listener): () => void {
    if (this.#disposed) return () => {};
    let record = this.#active.get(item);
    if (!record) {
      record = { listeners: new Set(), state: {} };
      this.#active.set(item, record);
      void this.#read(item, record);
    }
    record.listeners.add(listener);
    listener(record.state);
    return () => {
      record.listeners.delete(listener);
      if (!record.listeners.size && this.#active.get(item) === record) this.#active.delete(item);
    };
  }

  async #read(item: ItemId, record: Active): Promise<void> {
    if (this.#paused || this.#queued || this.#pending.has(item)) return;
    const generation = this.#generation;
    const loading = {};
    const current = () => generation === this.#generation && this.#active.get(item)?.state === loading;
    publish(record, loading);
    try {
      const page = await this.rpc("list_favorites", { item });
      if (current()) publish(record, { value: page.items.includes(item) });
    } catch (error) {
      if (!current()) return;
      if (errorCode(error) === "unauthorized") this.unauthorized();
      else publish(record, { failed: true });
    }
  }

  async toggle(item: ItemId): Promise<void> {
    const record = this.#active.get(item);
    const before = record?.state.value;
    if (!record || before === undefined || this.#pending.has(item) || this.#paused) return;
    const generation = this.#generation;
    const intent = { value: !before, busy: true };
    this.#pending.add(item);
    publish(record, intent);
    let failed = false;
    try {
      if (!this.#disposed && record.state === intent) {
        await this.rpc(before ? "unfavorite" : "favorite", { item }, undefined, { idempotency_key: newIdempotencyKey() });
      }
    } catch (error) {
      failed = true;
      if (!this.#disposed && errorCode(error) === "unauthorized") this.unauthorized();
    }
    if (!this.#pending.delete(item)) return;
    const current = this.#active.get(item);
    if (current) {
      const same = current.state === intent;
      if (same) publish(current, { value: failed ? before : !before, writeFailed: failed });
      if (!same || failed || generation !== this.#generation) void this.#read(item, current);
    }
    if (!this.#queued && this.#ready) this.#notify(true);
  }

  invalidate(): void {
    if (this.#disposed || this.#paused) return;
    this.#generation++;
    this.#notify(false);
    if (this.#queued) return;
    this.#queued = true;
    queueMicrotask(() => {
      this.#queued = false;
      for (const [item, record] of this.#active) void this.#read(item, record);
      if (this.#ready) this.#notify(true);
    });
  }

  reset(): void {
    this.#paused = true;
    for (const record of this.#active.values()) publish(record, {});
    this.#notify(false);
  }

  dispose(): void {
    this.#disposed = true;
    for (const off of this.#disconnect) off();
    this.reset();
    this.#views.clear();
    this.#active.clear();
    this.#pending.clear();
  }
}
