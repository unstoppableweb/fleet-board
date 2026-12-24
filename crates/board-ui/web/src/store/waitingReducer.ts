import type { EventEnvelope, ItemCard } from "../api/types";
import { forRecipient } from "./selectedWait";

type Write = { card: ItemCard; key: string; if_version?: number };
type Check = { card: ItemCard; through?: number; write?: Write; cursor?: string; comment?: string };
type Mark = { wait: string; version: number; label: "Answered" | "Cleared" };
type Row = { card: ItemCard; check?: Check; mark?: Mark };
type Cards = ReadonlyMap<string, ItemCard | null>;
export type WaitingInput =
  | { kind: "feed" | "page" | "address" | "event"; cards: readonly ItemCard[]; read?: number; before?: Cards }
  | { kind: "refresh"; after: number; reset?: boolean }
  | { kind: "drop"; id: string; reason: "deleted" | "forbidden" | "not_found" }
  | { kind: "history"; check: Check; events?: readonly EventEnvelope[]; more?: boolean }
  | { kind: "write"; write: Write | null }
  | { kind: "written"; write: Write; cursor: string; comment?: { id: string }; item?: ItemCard };

export function createWaitingState(self: string) {
  return {
    self, latest: new Map<string, ItemCard | null>(), rows: new Map<string, Row>(),
    listed: new Set<string>(), address: undefined as string | undefined, paged: false,
    refresh: undefined as { after: number; reset?: boolean } | undefined,
    own: undefined as { write: Write; check?: Check; end?: EventEnvelope } | undefined,
  };
}
type State = ReturnType<typeof createWaitingState>;

type Change = { field?: string; from?: { wait_id?: string; agent?: { id: string } }; to?: { wait_id?: string } | null; comment?: string };
export const waitingEventCard = (data: unknown): ItemCard | undefined => (data as { item?: ItemCard } | null)?.item;
const changes = (data: unknown): Change[] => {
  const fields = (data as { changes?: unknown } | null)?.changes;
  return Array.isArray(fields) ? (fields as Change[]).filter((c) => c.field === "waiting_on") : [];
};
const version = (event?: EventEnvelope): number => waitingEventCard(event?.data)?.version ?? 0;

function historyEnd({ check, events, more }: Extract<WaitingInput, { kind: "history" }>): EventEnvelope | undefined {
  const { card, through, write, cursor, comment } = check;
  if (events === undefined) return;
  const wait = card.wait_id;
  const cutoff = write?.if_version ?? card.version;
  const newer = events.filter((e) => e.item === card.id && version(e) > cutoff);
  if (wait === undefined) return newer.find((e) => write !== undefined && e.actor === card.waiting_on?.id &&
    version(e) === cutoff + 1 && comment !== undefined && changes(e.data).some((c) =>
      c.to == null && c.from?.wait_id === undefined && c.from?.agent?.id === e.actor && c.comment === comment));
  if (more && !events.some((e) => version(e) > 0 && version(e) <= cutoff + 1)) return;
  if (newer.some((e) => changes(e.data).some((c) => c.to?.wait_id === wait && c.from?.wait_id !== wait))) return;
  for (const e of newer.reverse()) {
    for (const c of changes(e.data)) {
      if (c.from?.wait_id !== wait || c.to?.wait_id === wait || (through !== undefined && version(e) > through)) continue;
      return write === undefined || e.cursor === cursor || (comment !== undefined && c.comment === comment) ? e : undefined;
    }
  }
}

export function reduceWaiting(previous: State, input: WaitingInput): { state: State; effects: Check[] } {
  const state = { ...previous, latest: new Map(previous.latest), rows: new Map(previous.rows) };
  const { latest, rows } = state;
  const effects: Check[] = [];
  const active = (card?: ItemCard | null): boolean => card?.waiting_on?.id === state.self;
  const candidate = (row: Row, through?: number): void => {
    if (row.check !== undefined || row.mark !== undefined) return;
    const { card } = row;
    if (card.wait_id === undefined) { rows.delete(card.id); return; }
    const check = { card, through };
    rows.set(card.id, { card, check });
    effects.push(check);
  };
  const observe = (card: ItemCard, listed = false): void => {
    const { id } = card;
    const old = latest.get(id);
    if (old === null || (old !== undefined && old.version > card.version)) return;
    if (old?.version !== card.version) latest.set(id, card);
    const row = rows.get(id);
    const own = state.own;
    if (own?.write.card.id === id && active(card) && (own.write.card.wait_id !== card.wait_id ||
      (card.wait_id === undefined && own.write.card.waiting_since !== card.waiting_since) ||
      (own.end !== undefined && card.version > version(own.end)))) state.own = undefined;
    if (active(card)) {
      if (row?.check !== undefined && row.card.wait_id === card.wait_id &&
        (row.check.through === undefined ? !listed : card.version <= row.check.through)) {
        rows.set(id, { card, check: row.check });
        return;
      }
      if (row?.mark === undefined || card.version > row.mark.version) rows.set(id, { card });
    } else if (row !== undefined) candidate(row, card.version);
  };

  switch (input.kind) {
    case "write": state.own = input.write === null ? undefined : { write: input.write }; break;
    case "written": {
      if (state.own?.write !== input.write) break;
      if (input.item !== undefined) observe(forRecipient(input.item, state.self));
      const check = { ...input, card: input.write.card, comment: input.comment?.id };
      if (state.own?.write === input.write) state.own = { write: input.write, check };
      effects.push(check);
      break;
    }
    case "drop":
      latest.set(input.id, null);
      rows.delete(input.id);
      if (state.own?.write.card.id === input.id) state.own = undefined;
      break;
    case "refresh":
      state.refresh = input;
      if (input.reset) { latest.clear(); state.own = undefined; }
      break;
    case "history": {
      const { check } = input;
      const { id, wait_id: wait } = check.card;
      const row = rows.get(id);
      const pending = state.own?.check;
      const own = pending === check ? state.own : undefined;
      if ((row?.check !== check && own === undefined) || state.refresh?.reset) break;
      const end = historyEnd(input);
      const current = latest.get(id);
      const valid = end !== undefined && !(current && active(current) && current.version > version(end));
      if (row?.check === check || (valid && own && row && !row.mark && row.card.wait_id === wait)) {
        if (valid && wait !== undefined) {
          const card = forRecipient(waitingEventCard(end.data)!, state.self);
          if ((current?.version ?? 0) < card.version) latest.set(id, card);
          rows.set(id, { card: check.card, mark: { wait, version: card.version, label: end.actor === state.self ? "Answered" : "Cleared" } });
        } else if (current && active(current) && current.version > check.card.version) rows.set(id, { card: current });
        else if (!own && pending?.card.id === id && pending.card.wait_id === wait) rows.set(id, { card: row!.card, check: pending });
        else rows.delete(id);
      }
      if (own !== undefined) state.own = valid && end.actor === state.self ? { write: own.write, end } : undefined;
      break;
    }
    default: {
      const { kind, cards, read = 0, before } = input;
      const reset = state.refresh?.reset;
      const qualifies = kind === "page" && state.refresh !== undefined && read > state.refresh.after;
      if (reset && !qualifies) break;
      if (qualifies) {
        rows.clear();
        if (!reset && before !== undefined) for (const card of latest.values()) {
          if (card && active(card) && before.get(card.id) !== card) rows.set(card.id, { card });
        }
        state.address = undefined;
        state.refresh = undefined;
      }
      if (kind === "address") {
        const old = state.address;
        state.address = cards[0]?.id;
        if (old !== undefined && old !== state.address && !state.listed.has(old) && rows.get(old)?.check === undefined && rows.get(old)?.mark === undefined) rows.delete(old);
      }
      const listed = kind === "page" || (kind === "feed" && !state.paged);
      for (const item of cards) {
        const card = forRecipient(item, state.self);
        if (kind === "page" && before?.get(card.id) === null) latest.delete(card.id);
        if (listed || kind === "address" || latest.has(card.id) || (kind === "event" && active(card))) observe(card, listed);
      }
      if (listed) {
        state.paged ||= kind === "page";
        state.listed = new Set(cards.map(({ id }) => id));
        if (!qualifies) for (const [id, row] of rows) {
          if (id === state.address || state.listed.has(id) || (before !== undefined && latest.get(id) !== before.get(id))) continue;
          candidate(row);
        }
      }
    }
  }
  return { state, effects };
}
