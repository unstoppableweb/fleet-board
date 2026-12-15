import { errorCode } from "../api/client";
import { cursorSeq, cursorStoreId, kindOfId, type EventEnvelope, type ResolvedRef, type Rpc } from "../api/types";

type Item = ResolvedRef["item"];
type Listener = () => void;
interface Entry {
  ref: string;
  listeners: Set<Listener>;
  item?: Item;
  seq: number;
  minimum: number;
}

function valid(item: Item): boolean {
  return !!item && typeof item.id === "string" && /^(tsk|prj)_[a-z0-9]{1,64}$/.test(item.id) && kindOfId(item.id) === item.kind
    && typeof item.board_id === "string" && /^brd_[a-z0-9]{1,64}$/.test(item.board_id)
    && typeof item.board_slug === "string" && /^[a-z0-9][a-z0-9-]{0,39}$/.test(item.board_slug)
    && Number.isSafeInteger(item.number) && item.number > 0
    && typeof item.title === "string" && item.title.length > 0 && item.title.length <= 600
    && typeof item.status_category === "string";
}

export class TaskRefs {
  private entries = new Map<string, Entry>();
  private byId = new Map<string, Set<Entry>>();
  private pending = new Set<Entry>();
  private frame?: number;
  private flight?: { batch: Map<string, Entry>; events: Map<string, number>; overflow: boolean; abort: AbortController };
  private generation = 0;

  constructor(private rpc: Rpc, private store: string, private unauthorized: Listener) {}

  get(ref: string): Item | undefined {
    return this.entries.get(ref)?.item;
  }

  watch(refs: string[], changed: Listener): Listener {
    const active: Entry[] = [];
    for (const ref of refs) {
      let entry = this.entries.get(ref);
      if (!entry) {
        if (this.entries.size >= 2000) continue;
        entry = { ref, listeners: new Set(), seq: -1, minimum: 0 };
        this.entries.set(ref, entry);
        this.pending.add(entry);
      }
      entry.listeners.add(changed);
      active.push(entry);
    }
    this.schedule();
    return () => {
      for (const entry of active) entry.listeners.delete(changed);
      queueMicrotask(() => {
        for (const entry of active) {
          if (entry.listeners.size || this.entries.get(entry.ref) !== entry) continue;
          this.pending.delete(entry);
          this.entries.delete(entry.ref);
          this.set(entry, undefined, new Set());
        }
      });
    };
  }

  private set(entry: Entry, item: Item | undefined, changed: Set<Listener>): void {
    const old = entry.item;
    if (old) {
      const keys = this.byId.get(old.id);
      keys?.delete(entry);
      if (!keys?.size) this.byId.delete(old.id);
    }
    entry.item = item;
    if (item) {
      let keys = this.byId.get(item.id);
      if (!keys) this.byId.set(item.id, keys = new Set());
      keys.add(entry);
    }
    if (old?.id !== item?.id || old?.title !== item?.title || old?.status_category !== item?.status_category
        || old?.board_id !== item?.board_id || old?.board_slug !== item?.board_slug || old?.number !== item?.number) {
      entry.listeners.forEach((notify) => changed.add(notify));
    }
  }

  refresh(localBoard?: string): void {
    for (const entry of this.entries.values()) {
      const item = entry.item;
      if (item && item.board_id === localBoard && entry.ref === `${item.board_slug}#${item.number}`) continue;
      if (!this.flight?.batch.has(entry.ref)) this.pending.add(entry);
    }
    this.schedule();
  }

  applyEvent(event: EventEnvelope): void {
    if (cursorStoreId(event.cursor) !== this.store) return;
    const { kind, seq } = event;
    const reset = /^(board_updated|board_deleted|member_joined|member_left|member_role_changed)$/.test(kind);
    if (!reset && !/^item_(created|updated|moved|claimed|released|deleted|board_changed)$/.test(kind)) return;
    const data = event.data as { item_id?: string; item?: { id?: string; number?: number } } | null;
    const id = event.item ?? data?.item_id ?? data?.item?.id;
    const flight = this.flight;
    if (id && flight) {
      if (flight.events.size >= 2000) flight.overflow = true;
      else flight.events.set(id, Math.max(seq, flight.events.get(id) ?? 0));
    }
    const arrival = kind === "item_created" || kind === "item_board_changed";
    const remove = reset || kind === "item_deleted" || kind === "item_board_changed";
    const changed = new Set<Listener>();
    const candidates = reset || !id || arrival ? this.entries.values() : this.byId.get(id) ?? [];
    for (const entry of candidates) {
      if (seq <= entry.seq || seq <= entry.minimum) continue;
      if (!reset && id && entry.item?.id !== id) {
        if (entry.item || !arrival || (data?.item?.number && !entry.ref.endsWith(`#${data.item.number}`))) continue;
      }
      entry.minimum = seq;
      if (remove) this.set(entry, undefined, changed);
      if (!flight?.batch.has(entry.ref)) this.pending.add(entry);
    }
    this.schedule();
    changed.forEach((notify) => notify());
  }

  private schedule(): void {
    if (!this.flight && this.pending.size && this.frame === undefined) {
      this.frame = requestAnimationFrame(() => void this.flush());
    }
  }

  async flush(): Promise<void> {
    this.frame = undefined;
    if (this.flight || !this.pending.size) return;
    const batch = new Map<string, Entry>();
    for (const entry of this.pending) {
      this.pending.delete(entry);
      if (entry.listeners.size) batch.set(entry.ref, entry);
      if (batch.size === 100) break;
    }
    if (!batch.size) return;
    const generation = this.generation;
    const flight = { batch, events: new Map<string, number>(), overflow: false, abort: new AbortController() };
    this.flight = flight;
    const answers = new Map<string, Item>();
    let seq = -1;
    try {
      const result = await this.rpc("resolve_items", { refs: [...batch.keys()] }, flight.abort.signal);
      if (generation !== this.generation) return;
      if (cursorStoreId(result.cursor) === this.store && cursorSeq(result.cursor) > 0 && Array.isArray(result.items)) {
        seq = cursorSeq(result.cursor);
        for (const row of result.items) {
          if (batch.has(row?.ref) && valid(row.item)) answers.set(row.ref, row.item);
        }
      }
    } catch (error) {
      if (generation !== this.generation) return;
      if (errorCode(error) === "unauthorized") this.unauthorized();
    }
    this.flight = undefined;
    const changed = new Set<Listener>();
    for (const [ref, entry] of batch) {
      if (this.entries.get(ref) !== entry) continue;
      const item = answers.get(ref);
      const latest = item ? flight.events.get(item.id) ?? 0 : 0;
      if (seq >= 0 && (flight.overflow || seq < Math.max(entry.minimum, entry.seq, latest))) {
        entry.minimum = Math.max(entry.minimum, latest);
        this.pending.add(entry);
        continue;
      }
      if (seq >= 0) entry.seq = seq;
      this.set(entry, item, changed);
    }
    this.schedule();
    changed.forEach((notify) => notify());
  }

  dispose(): void {
    this.generation++;
    if (this.frame !== undefined) cancelAnimationFrame(this.frame);
    this.flight?.abort.abort();
    this.flight = undefined;
    this.entries.clear();
    this.pending.clear();
    this.byId.clear();
  }
}
