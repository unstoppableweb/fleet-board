import type { EventEnvelope, ItemCard } from "../api/types";

interface MilestoneEntry {
  name: string | null;
  seq: number;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** Sequence-ordered milestone names and deletions (newest seq wins). */
export class MilestoneMap {
  private readonly state = new Map<string, MilestoneEntry>();

  clear(): void {
    this.state.clear();
  }

  /** Applies a milestone catalog event; returns the updated id and name (null on delete) when held cards must refresh. */
  applyEvent(event: EventEnvelope): { id: string; name: string | null } | undefined {
    const data = isRecord(event.data) ? event.data : undefined;
    if (data === undefined) return undefined;
    if (event.kind === "project_milestone_created" || event.kind === "project_milestone_renamed") {
      const m = isRecord(data.milestone) ? data.milestone : undefined;
      const id = typeof m?.id === "string" ? m.id : undefined;
      const name = typeof m?.name === "string" ? m.name : undefined;
      if (id === undefined || name === undefined) return undefined;
      const prev = this.state.get(id);
      if (prev !== undefined && prev.seq > event.seq) return undefined;
      this.state.set(id, { name, seq: event.seq });
      return event.kind === "project_milestone_renamed" ? { id, name } : undefined;
    }
    if (event.kind === "project_milestone_deleted") {
      const id = typeof data.milestone_id === "string" ? data.milestone_id : undefined;
      if (id === undefined) return undefined;
      const prev = this.state.get(id);
      if (prev !== undefined && prev.seq > event.seq) return undefined;
      this.state.set(id, { name: null, seq: event.seq });
      return { id, name: null };
    }
    return undefined;
  }

  /** Records a card's milestone at `seq`; returns `{ id, name }` when a newer name is learned. */
  observe(card: ItemCard, seq?: number): { id: string; name: string } | undefined {
    const m = card.milestone;
    if (m === undefined || seq === undefined) return undefined;
    const held = this.state.get(m.id);
    if (held !== undefined && held.seq >= seq) return undefined;
    this.state.set(m.id, { name: m.name, seq });
    return held === undefined || held.name !== m.name ? { id: m.id, name: m.name } : undefined;
  }

  /** Reconciles `card` against newer known state and records newer info from `card` at `seq`. */
  reconcile(card: ItemCard, seq?: number): { card: ItemCard; updated?: { id: string; name: string } } {
    const m = card.milestone;
    if (m === undefined) return { card };
    const held = this.state.get(m.id);
    if (held !== undefined && (held.name === null || (seq !== undefined && held.seq > seq))) {
      return { card: this.applyTo(card) };
    }
    const updated = this.observe(card, seq);
    return { card, updated };
  }

  /** Records a milestone's name at `seq` when absent or at a higher sequence. */
  note(id: string, name: string, seq: number): void {
    const held = this.state.get(id);
    if (held === undefined || seq > held.seq) this.state.set(id, { name, seq });
  }

  /** Known name for `id` when present and active, else `fallback`. */
  nameOf(id: string, fallback: string): string {
    const held = this.state.get(id);
    return held !== undefined && held.name !== null ? held.name : fallback;
  }

  /** True when a deletion event for `id` sits at a higher sequence than `seq`. */
  isDeletedAfter(id: string, seq: number): boolean {
    const held = this.state.get(id);
    return held !== undefined && held.name === null && held.seq > seq;
  }

  /** Applies the current known name or deletion to `card`. */
  applyTo(card: ItemCard): ItemCard {
    const m = card.milestone;
    if (m === undefined) return card;
    const held = this.state.get(m.id);
    if (held === undefined) return card;
    if (held.name === null) {
      const { milestone: _gone, ...rest } = card;
      return rest;
    }
    return held.name === m.name ? card : { ...card, milestone: { id: m.id, name: held.name } };
  }
}
