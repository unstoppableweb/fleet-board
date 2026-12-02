// The board settings page's status sets, both kinds (the board store holds
// only its view's kind). A lazy store piece fed like the Members list: full
// sets (`get_board`, `update_board`'s and a reorder's answers,
// `statuses_reordered`), single rows (`status_created`/`_updated` and the
// create and update answers) and deletions, each as of its seq. Statuses
// carry no version, so each row keeps the seq it is known as of: a delayed
// read never restores a deleted status or undoes a newer change. Positions
// stay dense (0..n-1), as the daemon keeps them: only a full set at least as
// new as the newest one held places rows (its own rows deleted since are
// dropped and the rest renumbered), a deletion closes its gap, and a row's
// update never moves it (`update_status` cannot). A reorder shows at once
// (an overlay) until its own answer settles it. `reset` starts a new
// timeline (a restore can rewind seqs in the same store).
import { cursorSeq, cursorStoreId, type Cursor, type EventEnvelope, type ItemKind, type Status, type StatusId } from "../api/types";

interface KindSet {
  /** Each status, with the seq its content is known as of. */
  rows: Map<StatusId, { status: Status; seq: number; provisional?: true }>;
  /** Deleted ids (never reused): no older source brings them back. */
  gone: Set<StatusId>;
  /** The newest full set's seq: a row older than it that the set left out was deleted. */
  seq: number;
  loaded: boolean;
  /** An optimistic reorder waiting for its answer. */
  pending: { token: symbol; order: readonly StatusId[] } | null;
}

const KINDS: readonly ItemKind[] = ["task", "project"];
const fresh = (): Record<ItemKind, KindSet> => ({
  task: { rows: new Map(), gone: new Set(), seq: -1, loaded: false, pending: null },
  project: { rows: new Map(), gone: new Set(), seq: -1, loaded: false, pending: null },
});

const byPlace = (a: Status, b: Status): number => a.position - b.position || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);

function isStatus(value: unknown): value is Status {
  if (typeof value !== "object" || value === null) return false;
  const s = value as Record<string, unknown>;
  return typeof s.id === "string" && typeof s.name === "string" && typeof s.position === "number" && (s.kind === "task" || s.kind === "project");
}

export class StatusSets {
  private sets = fresh();
  /** The store id the sets belong to; seqs compare only within one timeline. */
  private store: string | null = null;
  /**
   * The newest board event applied (the stream delivers in seq order). A
   * create's answer ahead of it shows its status at once, provisionally after
   * every placed one, until its own `status_created` places it in the
   * stream's order: an earlier create by someone else lands before it.
   */
  private streamSeq = -1;
  private readonly listeners = new Set<() => void>();

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Whether a full set of `kind` has been read. */
  loaded(kind: ItemKind): boolean {
    return this.sets[kind].loaded;
  }

  /** Whether a reorder of `kind` is waiting for its answer. */
  reordering(kind: ItemKind): boolean {
    return this.sets[kind].pending !== null;
  }

  /** The kind's statuses in board order: a pending reorder's, else by position. */
  list(kind: ItemKind): Status[] {
    const set = this.sets[kind];
    const held = [...set.rows.values()].map((row) => row.status).sort(byPlace);
    const order = set.pending?.order;
    if (order === undefined) return held;
    // Statuses the reorder did not name (created meanwhile) keep their place after it.
    const rank = new Map(order.map((id, index) => [id, index]));
    return held.sort((a, b) => (rank.get(a.id) ?? order.length + a.position) - (rank.get(b.id) ?? order.length + b.position));
  }

  /**
   * Starts a new timeline: everything held is forgotten (rows, tombstones,
   * seqs, the store id, a pending reorder). For a board reload after a reset
   * (a backup restore keeps the store id and can rewind seqs); the caller
   * reads the sets again and drops answers to requests sent before it.
   */
  reset(): void {
    this.sets = fresh();
    this.store = null;
    this.streamSeq = -1;
    this.emit();
  }

  /** A whole set as of `cursor`. A set from another store than the one known starts a new timeline. */
  applySet(kind: ItemKind, statuses: readonly Status[], cursor: Cursor): void {
    if (!this.sameStore(cursor)) {
      this.store = cursorStoreId(cursor);
      this.sets = fresh();
      this.streamSeq = -1;
    }
    const seq = cursorSeq(cursor);
    const set = this.sets[kind];
    const listed = new Set(statuses.map((status) => status.id));
    for (const [id, row] of set.rows) {
      if (row.seq <= seq && !listed.has(id)) {
        set.rows.delete(id);
        set.gone.add(id);
      }
    }
    // A set at least as new as the newest held says where every status is: its
    // rows deleted since it are dropped and the rest renumbered in its order
    // (the daemon closes each gap). An older one brings content only.
    const places =
      seq >= set.seq
        ? new Map(
            statuses
              .filter((status) => !set.gone.has(status.id))
              .sort(byPlace)
              .map((status, index) => [status.id, index]),
          )
        : undefined;
    for (const status of statuses) this.put(set, status, seq, places?.get(status.id));
    set.seq = Math.max(set.seq, seq);
    set.loaded = true;
    this.compact(set);
    this.emit();
  }

  /** One status as of `cursor` (a create or update answer). */
  applyRow(status: Status, cursor: Cursor, fromStream = false): void {
    if (!this.sameStore(cursor) || !KINDS.includes(status.kind)) return;
    const set = this.sets[status.kind];
    this.put(set, status, cursorSeq(cursor), undefined, fromStream);
    this.compact(set);
    this.emit();
  }

  /**
   * A deleted status (its answer or event): gone for good. The daemon closes
   * the gap (the rest renumbered 0..n-1) and says so only with
   * `status_deleted`, so the held rows close it too, in whatever order the
   * deletions arrive.
   */
  applyDeleted(kind: ItemKind, id: StatusId, cursor: Cursor): void {
    if (!this.sameStore(cursor) || !KINDS.includes(kind)) return;
    const set = this.sets[kind];
    set.rows.delete(id);
    set.gone.add(id);
    this.compact(set);
    this.emit();
  }

  /** A board stream event: the status events of either kind. */
  applyEvent(event: EventEnvelope): void {
    const data = (typeof event.data === "object" && event.data !== null ? event.data : {}) as Record<string, unknown>;
    if (!this.sameStore(event.cursor)) return;
    this.streamSeq = Math.max(this.streamSeq, event.seq);
    const kind = data.kind as ItemKind;
    switch (event.kind) {
      case "status_created":
      case "status_updated":
        if (isStatus(data.status)) this.applyRow(data.status, event.cursor, true);
        break;
      case "statuses_reordered":
        if (KINDS.includes(kind) && Array.isArray(data.statuses)) this.applySet(kind, data.statuses.filter(isStatus), event.cursor);
        break;
      case "status_deleted":
        if (typeof data.status_id === "string") this.applyDeleted(kind, data.status_id, event.cursor);
        break;
    }
  }

  /** Shows `order` at once; `endReorder` with the returned token drops it (answered or refused). */
  beginReorder(kind: ItemKind, order: readonly StatusId[]): symbol {
    const token = Symbol(kind);
    this.sets[kind].pending = { token, order };
    this.emit();
    return token;
  }

  endReorder(kind: ItemKind, token: symbol): void {
    const set = this.sets[kind];
    if (set.pending?.token !== token) return;
    set.pending = null;
    this.emit();
  }

  /**
   * Whether `cursor` is from the store the sets belong to. Until one is known
   * (the page taps the stream before its first `get_board` answers), the first
   * cursor seen sets it: an event that lands before an older read is kept, and
   * that read, from the same store, then applies by seq around it.
   */
  private sameStore(cursor: Cursor): boolean {
    this.store ??= cursorStoreId(cursor);
    return cursorStoreId(cursor) === this.store;
  }

  /**
   * One row as of `seq`, placed at `place` when a full set gives it one. A
   * held row otherwise keeps its place: an update never moves a status, and
   * its position is in its own seq's numbering.
   */
  private put(set: KindSet, status: Status, seq: number, place?: number, fromStream = false): void {
    if (set.gone.has(status.id)) return;
    const held = set.rows.get(status.id);
    /** Where the stream's order appends a status: after every placed one. */
    const appended = (): number => [...set.rows.values()].filter((row) => row !== held && row.provisional === undefined).length;
    // Not held: a source older than the newest full set describes a status that set left out.
    if (held ? held.seq > seq : seq < set.seq) {
      // Newer content (a later answer), but the set or the status's own event places it.
      if (held !== undefined && place !== undefined) held.status = { ...held.status, position: place };
      else if (held?.provisional && fromStream) held.status = { ...held.status, position: appended() };
      if (held !== undefined && (place !== undefined || fromStream)) delete held.provisional;
      return;
    }
    // A create's answer ahead of the stream: shown last, placed by its own event.
    if (held === undefined && place === undefined && !fromStream && set.loaded && seq > this.streamSeq) {
      set.rows.set(status.id, { status: { ...status, position: set.rows.size }, seq, provisional: true });
      return;
    }
    if (place === undefined && held?.provisional && fromStream) {
      set.rows.set(status.id, { status: { ...status, position: appended() }, seq });
      return;
    }
    // A status not held yet, in a read set, goes after every held one: its own
    // position is in its seq's numbering, which may count statuses deleted
    // since the held ones were numbered. The daemon appends creates (this page
    // never sends `after`); a create placed mid-list comes with a
    // `statuses_reordered`, which places it.
    const position = place ?? held?.status.position ?? (set.loaded ? appended() : status.position);
    set.rows.set(status.id, { status: { ...status, position }, seq, ...(held?.provisional && place === undefined ? { provisional: true as const } : {}) });
  }

  /** Renumbers a read set's rows 0..n-1 in board order, as the daemon keeps them (partial sets keep their own numbers). */
  private compact(set: KindSet): void {
    if (!set.loaded) return;
    // Provisional rows (answers ahead of the stream) after every placed one.
    [...set.rows.values()]
      .sort((a, b) => Number(a.provisional ?? 0) - Number(b.provisional ?? 0) || byPlace(a.status, b.status))
      .forEach((row, index) => {
        if (row.status.position !== index) row.status = { ...row.status, position: index };
      });
  }

  private emit(): void {
    for (const listener of this.listeners) listener();
  }
}
