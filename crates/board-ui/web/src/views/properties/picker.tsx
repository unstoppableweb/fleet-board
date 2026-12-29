// A view's open property menu (lazy, with the menus): what a card's
// pick opens, and focus kept on the card a write moves or re-sorts. The entry side (`../properties.tsx`) only loads this.
import { createSignal, Show, type JSX } from "solid-js";
import type { ItemCard, ItemId } from "../../api/types";
import { rowHeight, type BoardCtx } from "../context";
import { boardMembershipGuidance } from "../../features";
import PropertyMenu from "./PropertyMenu";
import type { PropertyKind } from "./model";
import { pick, shown } from "./queue";
import { cardTarget, type PropertyWrites } from "./target";

export interface PickerEnv {
  notify(text: string): void;
  unauthorized(): void;
  /** A column's shown ids in order (by its `data-status`). */
  ids(column: string): readonly string[];
}

export interface PickerController {
  open(kind: PropertyKind, ctx: BoardCtx, id: ItemId, anchor: HTMLElement): void;
  assignMe(ctx: BoardCtx, id: ItemId): void;
  close(): void;
  view(): JSX.Element;
}

interface Open {
  kind: PropertyKind;
  ctx: BoardCtx;
  id: ItemId;
  anchor: HTMLElement;
}

const cardEl = (id: string): HTMLElement | undefined => document.querySelector<HTMLElement>(`[data-task="${CSS.escape(id)}"]`) ?? undefined;

/** One view's menus (call under the view's owner: it cleans up with it). */
export function pickerController(env: PickerEnv): PickerController {
  const [open, setOpen] = createSignal<Open | null>(null);
  /**
   * Focuses card `id` once it is rendered: if a re-sort moved it out of its
   * column's window, the column scrolls to it first; if it left the column
   * (filtered out), the card now at its old place takes the focus.
   */
  const focusCard = (id: string, column: string | undefined, at: number, tries = 3): void => {
    const el = cardEl(id);
    if (el) return el.focus();
    const scroll = column === undefined ? null : document.querySelector(`[data-status="${CSS.escape(column)}"] [data-scroll]`);
    if (column === undefined || !scroll || tries === 0) return;
    const ids = env.ids(column);
    const target = ids.includes(id) ? id : ids[Math.min(at, ids.length - 1)];
    if (target === undefined) return;
    const row = rowHeight();
    scroll.scrollTop = ids.indexOf(target) * row - (scroll.clientHeight - row) / 2;
    requestAnimationFrame(() => focusCard(target, column, at, tries - 1));
  };
  /**
   * Before a write that may move or re-sort the card: what puts focus that
   * fell off it back on it. It watches for about a second, since the card may
   * render again later (the unified view moves it on the daemon's event), and
   * stops once focus is somewhere else (the user moved on).
   */
  const keepFocus = (id: ItemId): (() => void) => {
    const column = cardEl(id)?.closest<HTMLElement>("[data-status]")?.dataset.status;
    const at = column === undefined ? -1 : env.ids(column).indexOf(id);
    return () => {
      let frames = 60;
      const watch = (): void => {
        const active = document.activeElement;
        if (active === null || active === document.body) focusCard(id, column, at);
        else if (!cardEl(id)?.contains(active)) return;
        if ((frames -= 1) > 0) requestAnimationFrame(watch);
      };
      watch();
    };
  };
  /** Not a member: say so instead of offering a menu whose every write fails. */
  const refused = (ctx: BoardCtx, id: ItemId): boolean => {
    const card = ctx.store.card(id);
    if (!card) return true;
    if (ctx.store.member !== false) return false;
    env.notify(boardMembershipGuidance(`Join this board to change ${ctx.slug()}#${card.number}.`, ctx.selfJoinAllowed));
    return true;
  };
  return {
    open(kind, ctx, id, anchor) {
      setOpen(null);
      if (!refused(ctx, id)) setOpen({ kind, ctx, id, anchor });
    },
    assignMe(ctx, id) {
      const self = ctx.self;
      if (refused(ctx, id) || self === null) return;
      const target = cardTarget(ctx, id);
      if (shown(target, "owner") !== self) void pick(target, "owner", (version, fresh) => target.write.owner(self, version, fresh), self);
    },
    close: () => setOpen(null),
    view: () => (
      <Show when={open()}>
        {(o) => {
          // Held as values: the menu calls back (focus return) after it has closed.
          const was = o();
          const target = cardTarget(was.ctx, was.id);
          const plain = target.write;
          // A write that moves or re-sorts the card keeps focus on it; where the card moves only
          // on the answer (the unified view), focus follows it then.
          const keeping =
            <T,>(send: (value: T, version: number, fresh?: ItemCard) => Promise<ItemCard | void>) =>
            (value: T, version: number, fresh?: ItemCard): Promise<ItemCard | void> => {
              if (was.anchor.matches("a.grouped-row[data-task]")) return send(value, version, fresh);
              const keep = keepFocus(was.id);
              const written = send(value, version, fresh);
              requestAnimationFrame(keep);
              const after = (): void => void requestAnimationFrame(keep);
              void written.then(after, after);
              return written;
            };
          const write: PropertyWrites = { ...plain, priority: keeping(plain.priority), status: keeping(plain.status) };
          target.write = write;
          return (
            <PropertyMenu
              kind={was.kind}
              target={target}
              anchor={() => (was.anchor.isConnected ? was.anchor : cardEl(was.id))}
              returnFocus={() => cardEl(was.id)}
              closed={() => setOpen(null)}
              titleSearch={was.ctx.titleSearch}
              presence={was.ctx.presence}
            />
          );
        }}
      </Show>
    ),
  };
}
