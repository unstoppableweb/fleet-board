// The pickers' write queue (lazy, with the menus). Every property
// write of an item, from every surface (a card's menus and keys, the item
// panel's menus and selects), goes through one queue per item: one write at
// a time, in pick order, so a later pick never reaches the daemon first.
//
// - A pick shows at once (`shown`), and stays shown until the item shows a
//   version at or after the write's answer. So a pick back to the value the
//   item showed before is a change, and is sent (the answer can come before
//   the item's event).
// - A write is bound to the board the pick was made on. Before it is sent,
//   the queue waits (briefly) until the item shows the previous write, checks
//   the board, and sends the item's version as `if_version`.
// - A version conflict reads the item again. On another board, the write is
//   dropped with a notice. A status is never sent again: the refusal shows
//   and the item is read again. Another property is sent once more only if
//   it still holds the value the pick was made against (labels are deltas,
//   so they are sent again).
import { createEffect, createRoot, createSignal, type Accessor, type Setter } from "solid-js";
import { isApiError } from "../../api/client";
import type { ItemCard } from "../../api/types";
import { onBoardEnd } from "../../store/onBoardEnd";
import type { PropertyKind } from "./model";
import type { PropertyTarget } from "./target";

export type Prop = PropertyKind;
export type Value = string | null;

/** A property's value on an item, for the props a pick sets to one value. */
export const READ: Partial<Record<Prop, (card: ItemCard | undefined) => Value>> = {
  status: (card) => card?.status_id ?? null,
  priority: (card) => card?.priority ?? null,
  owner: (card) => card?.owner?.id ?? null,
  project: (card) => card?.project_id ?? null,
  parent: (card) => card?.parent_id ?? null,
};

/** How long a write waits for the item to show the previous one before it is sent anyway. */
const CATCH_UP_MS = 2000;

interface Pick {
  value: Value;
  /** The version of the write's answer, once answered. */
  version?: number;
}
interface ItemQueue {
  /** The board of the latest pick. */
  board?: string;
  tail: Promise<unknown>;
  /** The newest version of the item that a write's answer or a read showed. */
  version: number;
  picks: Accessor<ReadonlyMap<Prop, Pick>>;
  setPicks: Setter<ReadonlyMap<Prop, Pick>>;
}
const queues = new Map<string, ItemQueue>();
// A known loss of an item's board drops its queue: nothing of it is shown or sent again.
onBoardEnd(queues, (queue) => queue.board, (queue) => queue.setPicks(new Map()));
const keyOf = (target: PropertyTarget): string => `${target.self ?? ""}\n${target.id}`;
function queueOf(key: string): ItemQueue {
  let queue = queues.get(key);
  if (queue === undefined) {
    const [picks, setPicks] = createSignal<ReadonlyMap<Prop, Pick>>(new Map());
    queue = { tail: Promise.resolve(), version: 0, picks, setPicks };
    queues.set(key, queue);
  }
  return queue;
}

/** The value of `prop` as shown: the latest pick the item does not show yet, else the item's own. */
export function shown(target: PropertyTarget, prop: Prop): Value {
  const card = target.card();
  const own = READ[prop]?.(card) ?? null;
  const pick = queueOf(keyOf(target)).picks().get(prop);
  if (pick === undefined || (pick.version !== undefined && card !== undefined && card.version >= pick.version)) return own;
  return pick.value;
}

/** Resolves once `card` shows `version` (or is gone), or after `CATCH_UP_MS`. */
function caughtUp(card: () => ItemCard | undefined, version: number): Promise<void> {
  const now = card();
  if (now === undefined || now.version >= version) return Promise.resolve();
  return new Promise((resolve) => {
    createRoot((dispose) => {
      let done = false;
      const finish = (): void => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        queueMicrotask(dispose);
        resolve();
      };
      const timer = setTimeout(finish, CATCH_UP_MS);
      createEffect(() => {
        const c = card();
        if (c === undefined || c.version >= version) finish();
      });
    });
  });
}

function versionConflict(error: unknown): boolean {
  return isApiError(error) && error.code === "conflict" && (error.details as { reason?: string } | undefined)?.reason === "version_mismatch";
}

/**
 * Queues a write of `prop` and resolves true when it was written. `send`
 * makes the write with `ifVersion` (and the item as read again after a
 * conflict); it answers the written item when it has it, and rejects on a
 * refusal. `value` is a one-value pick (shown at once); undefined for labels.
 */
export function pick(target: PropertyTarget, prop: Prop, send: (ifVersion: number, fresh: ItemCard | undefined, stopped: () => boolean) => Promise<ItemCard | void>, value?: Value): Promise<boolean> {
  if (target.unavailable?.()) return Promise.resolve(false);
  const key = keyOf(target);
  const queue = queueOf(key);
  const read = READ[prop];
  const base = value === undefined ? undefined : shown(target, prop);
  const board = target.card()?.board_id ?? target.boardId;
  queue.board = board;
  // Taken at the pick: none of its requests is sent after an access end.
  const since = target.rpc.access?.generation;
  const stopped = (): boolean => queues.get(key) !== queue || target.rpc.access?.generation !== since || target.unavailable?.() === true;
  let mine: Pick | undefined;
  if (value !== undefined) {
    mine = { value };
    queue.setPicks(new Map(queue.picks()).set(prop, mine));
  }
  const run = queue.tail.then(() => dispatch()).catch((): { ok: boolean; version?: number } => ({ ok: false }));
  queue.tail = run;
  return run.then(({ ok, version }) => {
    if (mine !== undefined && queue.picks().get(prop) === mine) {
      const next = new Map(queue.picks());
      // Failed: the item's own value shows again. Written: shown until the item shows the answer's version.
      if (ok && version !== undefined) next.set(prop, { value: mine.value, version });
      else next.delete(prop);
      queue.setPicks(next);
    }
    return ok;
  });

  async function dispatch(): Promise<{ ok: boolean; version?: number }> {
    await caughtUp(() => target.card(), queue.version);
    let fresh: ItemCard | undefined;
    for (let attempt = 0; ; attempt += 1) {
      if (stopped()) return { ok: false };
      let card = fresh ?? target.card();
      try {
        // Not shown, or older than what the queue knows (its board may be out of date): read it.
        if (card === undefined || card.version < queue.version) card = (await target.rpc("get_item", { item: target.id })).item;
      } catch (error) {
        if (!stopped()) target.report(error, prop);
        return { ok: false };
      }
      if (card.board_id !== board) {
        target.notify(`${target.ref()} moved to another board, so the change was not sent.`);
        return { ok: false };
      }
      const ifVersion = Math.max(card.version, queue.version);
      if (stopped()) return { ok: false };
      try {
        const written = await send(ifVersion, fresh, stopped);
        if (written) queue.version = Math.max(queue.version, written.version);
        return { ok: true, version: written ? written.version : undefined };
      } catch (error) {
        if (stopped()) return { ok: false };
        if (!versionConflict(error) || attempt > 0) {
          target.report(error, prop);
          if (versionConflict(error)) target.refresh?.();
          return { ok: false };
        }
        try {
          fresh = (await target.rpc("get_item", { item: target.id })).item;
        } catch {
          target.report(error, prop);
          return { ok: false };
        }
        queue.version = Math.max(queue.version, fresh.version);
        if (fresh.board_id !== board) {
          target.notify(`${target.ref()} moved to another board, so the change was not sent.`);
          return { ok: false };
        }
        // Someone else changed this property meanwhile (or any status change): their change stays.
        if (prop === "status" || (read !== undefined && read(fresh) !== base)) {
          target.report(error, prop);
          target.refresh?.();
          return { ok: false };
        }
      }
    }
  }
}
