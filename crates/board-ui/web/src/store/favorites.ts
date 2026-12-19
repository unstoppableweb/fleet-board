import { errorCode } from "../api/client";
import type { InboxEventEnvelope, ItemId, Rpc } from "../api/types";
import type { InboxUi } from "../views/Inbox";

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
  generation: number;
  state: Star;
  refresh?: boolean;
}

export function sessionFavorites(inbox: InboxUi): Favorites {
  return inbox.favorites ??= new Favorites(inbox, inbox.rpc, inbox.onUnauthorized);
}

export class Favorites {
  private readonly active = new Map<ItemId, Active>();
  private readonly pending = new Set<ItemId>();
  private readonly views = new Set<(ready: boolean) => void>();
  private readonly disconnect: (() => void)[];
  private paused = false;
  private disposed = false;
  private queued = false;

  constructor(feed: Feed, private readonly rpc: Rpc, private readonly unauthorized: () => void) {
    this.disconnect = [
      feed.onEvent((event) => { if (event.kind === "favorites_changed") this.invalidate(); }),
      feed.onReset(() => this.reset()),
      feed.controller.onReloaded(() => {
        this.paused = false;
        this.invalidate();
      }),
    ];
  }

  observe(listener: (ready: boolean) => void): () => void {
    this.views.add(listener);
    listener(this.ready);
    return () => this.views.delete(listener);
  }

  private get ready(): boolean {
    return !this.disposed && !this.paused && !this.pending.size;
  }

  watch(item: ItemId, listener: Listener): () => void {
    if (this.disposed) return () => {};
    let record = this.active.get(item);
    if (!record) {
      record = { listeners: new Set(), generation: 0, state: {} };
      this.active.set(item, record);
      if (!this.pending.has(item) && !this.paused && !this.queued) void this.read(item, record);
    }
    record.listeners.add(listener);
    listener(record.state);
    return () => {
      record.listeners.delete(listener);
      if (!record.listeners.size && this.active.get(item) === record) this.active.delete(item);
    };
  }

  private publish(record: Active, state: Star): void {
    record.state = state;
    for (const listener of record.listeners) listener(state);
  }

  private async read(item: ItemId, record: Active): Promise<void> {
    record.refresh = false;
    const generation = ++record.generation;
    const current = () => this.active.get(item) === record && record.generation === generation;
    this.publish(record, {});
    try {
      const page = await this.rpc("list_favorites", { item });
      if (current()) this.publish(record, { value: page.items.includes(item) });
    } catch (error) {
      if (!current()) return;
      if (errorCode(error) === "unauthorized") this.unauthorized();
      else this.publish(record, { failed: true });
    }
  }

  async toggle(item: ItemId): Promise<void> {
    const record = this.active.get(item);
    const before = record?.state.value;
    if (!record || before === undefined || this.pending.has(item) || this.paused) return;
    const generation = ++record.generation;
    this.pending.add(item);
    this.publish(record, { value: !before, busy: true });
    let failed = false;
    try {
      const { writeFavorite } = await import("../views/favoriteAction");
      if (this.disposed) return;
      if (generation === record.generation) await writeFavorite(this.rpc, item, !before);
    } catch (error) {
      failed = true;
      if (!this.disposed && errorCode(error) === "unauthorized") this.unauthorized();
    }
    if (this.disposed) return;
    this.pending.delete(item);
    const current = this.active.get(item);
    const same = current === record && generation === record.generation;
    if (same) this.publish(record, { value: failed ? before : !before, writeFailed: failed });
    if (current && !this.paused && !this.queued && (failed || !same || record.refresh)) void this.read(item, current);
    if (!this.queued && this.ready) for (const listener of this.views) listener(true);
  }

  invalidate(): void {
    if (this.disposed || this.paused) return;
    for (const [item, record] of this.active) {
      if (this.pending.has(item)) record.refresh = true;
      else record.generation++;
    }
    for (const listener of this.views) listener(false);
    if (this.queued) return;
    this.queued = true;
    queueMicrotask(() => {
      this.queued = false;
      if (this.paused || this.disposed) return;
      for (const [item, record] of this.active) {
        if (!this.pending.has(item)) void this.read(item, record);
      }
      if (this.ready) for (const listener of this.views) listener(true);
    });
  }

  reset(): void {
    this.paused = true;
    for (const record of this.active.values()) {
      record.generation++;
      this.publish(record, {});
    }
    for (const listener of this.views) listener(false);
  }

  dispose(): void {
    this.disposed = true;
    for (const off of this.disconnect) off();
    this.reset();
    this.views.clear();
    this.active.clear();
    this.pending.clear();
  }
}
