// What a property picker edits: one item, wherever it is shown. The
// card adapter writes through the board's RPC and lets the board's events
// update the card (the status move stays the board's optimistic move); the
// item panel builds its own target on its write paths (ItemPanel.tsx).
// The pickers send every write through the item's queue (`queue.ts`), which
// gives each one its `if_version`. Every write carries a fresh idempotency
// key. Lazy (the pickers' chunk).
import { isApiError, newIdempotencyKey } from "../../api/client";
import type { ItemCard, ItemKind, Label, LabelId, Priority, Rpc, Status, StatusId, UpdateItemParams } from "../../api/types";
import { boardMembershipGuidance } from "../../features";
import { redactText } from "../../safeLinks";
import type { BoardCtx } from "../context";
import { labelByName, type NewLabel } from "./model";
import type { Prop } from "./queue";

/** A write: sent with `ifVersion`; answers the written item when it has it; rejects on a refusal. */
type Send<T> = (value: T, ifVersion: number, fresh?: ItemCard) => Promise<ItemCard | void>;
export interface PropertyWrites {
  /** Settles once the move is answered (the card may move only then: the unified view). */
  status: Send<StatusId>;
  priority: Send<Priority>;
  /** An agent id; null clears the owner. `fresh`: the item as read after a conflict. */
  owner: Send<string | null>;
  labels: Send<{ add: string[]; remove: string[]; createMissing?: boolean }>;
  /** An item ref; null detaches. */
  project: Send<string | null>;
  parent: Send<string | null>;
}

export interface PropertyTarget {
  /** The item's id. */
  id: string;
  kind: ItemKind;
  card(): ItemCard | undefined;
  /** The item's reference (`slug#number`), for notices. */
  ref(): string;
  statuses(): readonly Status[];
  labels(): readonly Label[];
  /** This board's id (the title search lists its matches first; labels are created here). */
  boardId: string;
  slugOf(boardId: string): string | undefined;
  rpc: Rpc;
  /** The signed-in agent's id ("Assign to me"), null when signed out. */
  self: string | null;
  unavailable?(): boolean;
  pendingRefresh?(): Promise<void> | undefined;
  timeline?(): number;
  write: PropertyWrites;
  notify(text: string): void;
  /** Shows a refused write of `prop` in the surface's words. */
  report(error: unknown, prop: Prop): void;
  /** Reads the item again (after a refused status change). */
  refresh?(): void;
}

/** A write accepted before a refresh waits for the new read and rechecks access. */
export async function whenWritable<T>(target: PropertyTarget, run: () => T | Promise<T>): Promise<T> {
  for (;;) {
    if (target.unavailable?.()) throw new Error("The item is unavailable.");
    const pending = target.pendingRefresh?.();
    if (!pending) return run();
    await pending;
  }
}

/** A refusal in the board's words; undefined for one the app reports itself (a 403, a lost token). */
export function refusalText(error: unknown, what: string, ref: string, selfJoinAllowed: boolean): string | undefined {
  const code = isApiError(error) ? error.code : undefined;
  if (code === "forbidden" || code === "unauthorized") return undefined;
  const reason = isApiError(error) ? (error.details as { reason?: string } | undefined)?.reason : undefined;
  if (reason === "not_a_member") return boardMembershipGuidance(`Join this board to ${what} ${ref}.`, selfJoinAllowed, error);
  if (reason === "version_mismatch") return `Could not ${what} ${ref}: it changed meanwhile. It shows the change now.`;
  return `Could not ${what} ${ref}: ${error instanceof Error ? error.message : "error"}`;
}

/**
 * A label typed in the menu (parsed: `parseNewLabel`), created and applied: a
 * plain name in one write (`create_missing`), `Group/Name` as the group (found
 * or created), then the label in it, then applied. A name another session
 * took meanwhile is read back and used. Not atomic: a failure part-way leaves
 * at most an unused label. The menu runs it as one write in the item's queue,
 * the catalog writes included, so a later pick never overtakes it.
 */
export async function createLabel(target: PropertyTarget, parsed: NewLabel, ifVersion: number, fresh?: ItemCard): Promise<ItemCard | void> {
  const send = target.write.labels;
  if (parsed.group === undefined) return send({ add: [parsed.name], remove: [], createMissing: true }, ifVersion, fresh);
  // A name is unique on the board: one found elsewhere (another group, or a group's label as the group) is refused, never reused.
  const fits = (label: Label, group: LabelId | undefined): Label => {
    if (label.group !== group) throw new Error(`a label with that name already exists ${label.group === undefined ? "outside the group" : "in another group"}`);
    return label;
  };
  const ensure = (name: string, group?: LabelId): Promise<Label> => whenWritable(target, async () => {
    const known = labelByName(target.labels(), name);
    if (known) return fits(known, group);
    try {
      return (await target.rpc("create_label", { board: target.boardId, name, ...(group ? { group } : {}) })).label;
    } catch (error) {
      // Created meanwhile (by another session): read the catalog back.
      const listed = await whenWritable(target, () => target.rpc("list_labels", { board: target.boardId, limit: 500 }));
      const found = labelByName(listed.items, name);
      if (found) return fits(found, group);
      throw error;
    }
  });
  const group = await ensure(parsed.group);
  const label = await ensure(parsed.name, group.id);
  return whenWritable(target, () => send({ add: [label.id], remove: [] }, ifVersion, fresh));
}

/** How a card's notices name a refused write of each property. */
const CARD_WHAT: Partial<Record<Prop, string>> = {
  status: "move",
  priority: "set the priority of",
  owner: "set the owner of",
  labels: "change the labels of",
  project: "set the project of",
  parent: "set the parent of",
};

/** A card's target: the board view's or the unified view's card `id`. */
export function cardTarget(ctx: BoardCtx, id: string): PropertyTarget {
  // The store is plain; the view's ticks make the open menu follow it (a pick, another session's change).
  const card = (): ItemCard | undefined => {
    ctx.view.card(id);
    return ctx.store.card(id);
  };
  const ref = (): string => `${ctx.slug()}#${card()?.number ?? "?"}`;
  const notify = (text: string): void => ctx.notify(redactText(text));
  const update = (params: Omit<UpdateItemParams, "item">, ifVersion: number): Promise<ItemCard> =>
    ctx.rpc("update_item", { item: id, ...params, if_version: ifVersion }, undefined, { idempotency_key: newIdempotencyKey() }).then((result) => result.item);
  const settled = (result: { ok: true } | { ok: false; error: unknown }): void => {
    if (!result.ok) throw result.error;
  };
  return {
    id,
    get kind() {
      return card()?.kind ?? ctx.kind;
    },
    card,
    ref,
    statuses: () => {
      ctx.view.board();
      return ctx.store.statuses();
    },
    labels: () => {
      ctx.view.labels();
      return ctx.store.labels();
    },
    boardId: ctx.store.board()?.id ?? "",
    slugOf: (boardId) => (boardId === ctx.store.board()?.id ? ctx.slug() : ctx.boardSlug(boardId)),
    rpc: ctx.rpc,
    self: ctx.self,
    unavailable: () => {
      ctx.view.board();
      return ctx.unavailable?.() === true || ctx.store.member === false;
    },
    notify,
    report: (error, prop) => {
      const reason = isApiError(error) ? (error.details as { reason?: string } | undefined)?.reason : undefined;
      if (prop === "owner" && (reason === "already_owned" || reason === "owner_mismatch")) return notify(`Someone else owns ${ref()} now. Open the task to take it over.`);
      const text = refusalText(error, CARD_WHAT[prop] ?? "change", ref(), ctx.selfJoinAllowed);
      if (text !== undefined) notify(text);
    },
    write: {
      status: (status, ifVersion) => ctx.controller.move(id, status, "top", undefined, ifVersion).then(settled),
      priority: (level, ifVersion) => ctx.controller.setPriority(id, level, newIdempotencyKey(), ifVersion).then(settled),
      owner: (owner, ifVersion, fresh) => {
        // Guarded by the owner as known at `ifVersion` too: another agent's claim is never
        // taken over from a card (the task's panel asks first).
        const known = fresh ?? card();
        const shown = known !== undefined && known.version >= ifVersion ? { if_owner: known.owner ? { id: known.owner.id, name: known.owner.name } : null } : {};
        return ctx.rpc("set_owner", { item: id, ...(owner ? { owner } : {}), ...shown, if_version: ifVersion }, undefined, { idempotency_key: newIdempotencyKey() }).then((result) => result.item);
      },
      labels: (change, ifVersion) => update({ ...(change.add.length ? { add_labels: change.add } : {}), ...(change.remove.length ? { remove_labels: change.remove } : {}), ...(change.createMissing ? { create_missing: true } : {}) }, ifVersion),
      project: (project, ifVersion) => update({ project }, ifVersion),
      parent: (parent, ifVersion) => update({ parent }, ifVersion),
    },
  };
}
