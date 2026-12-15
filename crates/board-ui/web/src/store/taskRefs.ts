import { errorCode, isApiError } from "../api/client";
import { cursorSeq, cursorStoreId, kindOfId, type EventEnvelope, type ResolvedRef, type Rpc } from "../api/types";

type Item = ResolvedRef["item"];
type Listener = () => void;
const READ_MS = 10_000;
export const REFRESH_MS = 30_000;
const HOSTED_FRESH_MS = 45_000;
const MAX_ENTRIES = 2000;
const MAX_WAITING_DOCUMENTS = 4000;
const MAX_PANEL_CHIPS = 200;

interface Entry {
  ref: string;
  listeners: Set<Listener>;
  item?: Item;
  until: number;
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
  available = MAX_PANEL_CHIPS;
  private entries = new Map<string, Entry>();
  private waiting = new Set<Listener>();
  private limited = new Set<Listener>();
  private byId = new Map<string, Set<Entry>>();
  private pending = new Set<Entry>();
  private frame?: number;
  private flight?: { batch: Map<string, Entry>; events: Map<string, number>; overflow: boolean; abort: AbortController };
  private timer?: ReturnType<typeof setTimeout>;
  private expiry?: ReturnType<typeof setTimeout>;

  constructor(private rpc: Rpc, private store: string, private unauthorized: Listener, private localBoard?: string) {}

  get(ref: string): Item | undefined {
    const entry = this.entries.get(ref);
    if (entry?.item && entry.until > Date.now()) return entry.item;
  }

  watch(refs: string[], changed: Listener, used = 0, limited = false): Listener {
    this.available -= used;
    if (limited) this.limited.add(changed);
    const active: Entry[] = [];
    const admit = () => {
      refs = refs.filter((ref) => {
        let entry = this.entries.get(ref);
        if (!entry) {
          if (this.entries.size >= MAX_ENTRIES) return true;
          entry = { ref, listeners: new Set(), seq: -1, minimum: 0, until: Infinity };
          this.entries.set(ref, entry);
          this.pending.add(entry);
        }
        entry.listeners.add(changed);
        active.push(entry);
        return false;
      });
      if (!refs.length) this.waiting.delete(admit);
    };
    admit();
    if (refs.length && this.waiting.size < MAX_WAITING_DOCUMENTS) this.waiting.add(admit);
    this.schedule();
    return () => {
      this.available += used;
      this.limited.delete(changed);
      this.waiting.delete(admit);
      for (const entry of active) entry.listeners.delete(changed);
      queueMicrotask(() => {
        let freed = false;
        for (const entry of active) {
          if (entry.listeners.size || this.entries.get(entry.ref) !== entry) continue;
          this.entries.delete(entry.ref);
          this.pending.delete(entry);
          this.set(entry, undefined, new Set());
          freed = true;
        }
        if (freed) this.waiting.forEach((retry) => retry());
        this.schedule();
        if (used && this.available) {
          for (const notify of [...this.limited]) {
            if (!this.available) break;
            notify();
          }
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
    const now = Date.now();
    if (entry.until <= now || old?.id !== item?.id || old?.title !== item?.title || old?.status_category !== item?.status_category
        || old?.board_id !== item?.board_id || old?.board_slug !== item?.board_slug || old?.number !== item?.number) {
      entry.listeners.forEach((notify) => changed.add(notify));
    }
    entry.until = item && !this.localBoard ? now + HOSTED_FRESH_MS : Infinity;
  }

  private expire(changed = new Set<Listener>()): void {
    clearTimeout(this.expiry);
    const now = Date.now();
    let next = Infinity;
    for (const entry of this.entries.values()) {
      if (entry.until <= now) this.set(entry, undefined, changed);
      next = Math.min(next, entry.until);
    }
    if (next < Infinity) this.expiry = setTimeout(() => this.expire(), next - now);
    changed.forEach((notify) => notify());
  }

  refresh(): void {
    for (const entry of this.entries.values()) {
      const item = entry.item;
      if (item && item.board_id === this.localBoard && entry.ref === `${item.board_slug}#${item.number}`) continue;
      this.pending.add(entry);
    }
    this.schedule();
  }

  applyEvent(event: EventEnvelope, viewer?: string | null): void {
    if (cursorStoreId(event.cursor) !== this.store) return;
    const { kind, seq } = event;
    const data = event.data as { fields?: string[]; agent?: { id: string }; item_id?: string; item?: { id?: string; number?: number } } | null;
    const reset = kind === "board_updated"
      ? !Array.isArray(data?.fields) || data.fields.some((field) => /slug|alias|access/.test(field))
      : kind === "board_deleted" || (kind.startsWith("member_") && data?.agent?.id === viewer);
    if (!reset && !/^item_(created|updated|moved|claimed|released|deleted|board_changed)$/.test(kind)) return;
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
    const flight = { batch, events: new Map<string, number>(), overflow: false, abort: new AbortController() };
    this.flight = flight;
    const timeout = new Promise<never>((_, reject) => {
      this.timer = setTimeout(() => {
        reject();
        flight.abort.abort();
      }, READ_MS);
    });
    const answers = new Map<string, Item>();
    let seq = -1;
    let affected = batch;
    let unauthorized = false;
    try {
      const result = await Promise.race([this.rpc("resolve_items", { refs: [...batch.keys()] }, flight.abort.signal), timeout]);
      if (flight !== this.flight) return;
      if (cursorStoreId(result.cursor) === this.store && cursorSeq(result.cursor) > 0 && Array.isArray(result.items)) {
        seq = cursorSeq(result.cursor);
        for (const row of result.items) {
          if (batch.has(row?.ref) && valid(row.item)) answers.set(row.ref, row.item);
        }
      }
    } catch (error) {
      if (flight !== this.flight) return;
      const status = isApiError(error) ? error.status : undefined;
      const code = errorCode(error);
      unauthorized = status === 401 || code === "unauthorized";
      if (unauthorized || status === 403 || code === "forbidden" || code === "not_found") affected = this.entries;
    }
    clearTimeout(this.timer);
    this.flight = undefined;
    const changed = new Set<Listener>();
    for (const [ref, entry] of affected) {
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
    this.expire(changed);
    if (unauthorized) this.unauthorized();
  }

  dispose(): void {
    clearTimeout(this.timer);
    clearTimeout(this.expiry);
    if (this.frame !== undefined) cancelAnimationFrame(this.frame);
    this.flight?.abort.abort();
    this.flight = undefined;
    this.entries.clear();
    this.waiting.clear();
    this.limited.clear();
    this.pending.clear();
    this.byId.clear();
  }
}
