// Keep long lists short while leaving every row reachable.
import { createMemo, createSignal, Show, type Accessor, type JSX } from "solid-js";
import { ChevronDownIcon } from "../ui/icons";
import { FOCUSABLE } from "../ui/layers";

export const GUTTER_LIST_CAP = 5;

export function capped<T>(items: Accessor<readonly T[]>, keep?: Accessor<T | undefined>, key: (row: T) => unknown = (row) => row) {
  const [open, setOpen] = createSignal(false);
  let expanded = false;
  let list: HTMLElement | undefined;
  let button: HTMLButtonElement | undefined;
  const restore = (index: number, control = 0): void => {
    const panel = list?.closest<HTMLElement>(".item-panel");
    queueMicrotask(() => {
      if (document.activeElement !== document.body) return;
      const row = list?.children[index] ?? list?.lastElementChild;
      (row?.querySelectorAll<HTMLElement>(FOCUSABLE)[control] ?? panel)?.focus({ preventScroll: true });
    });
  };
  const shown = createMemo<readonly T[]>((before) => {
    const all = items();
    const active = document.activeElement;
    const row = active?.closest("li");
    const at = list && row?.parentElement === list ? Array.prototype.indexOf.call(list.children, row) : -1;
    const previous = before[at];
    if (previous !== undefined) {
      const next = all.findIndex((item) => key(item) === key(previous));
      if (next >= GUTTER_LIST_CAP) expanded = true;
      if (next !== at || all[next] !== previous) {
        const control = Array.prototype.indexOf.call(row!.querySelectorAll(FOCUSABLE), active);
        restore(next < 0 ? at : next, Math.max(0, control));
      }
    }
    const held = keep?.();
    if (held !== undefined && all.indexOf(held) >= GUTTER_LIST_CAP) expanded = true;
    const rows = open() || expanded ? all : all.slice(0, GUTTER_LIST_CAP);
    if (active === button && rows.length === all.length) restore(GUTTER_LIST_CAP);
    return rows;
  }, []);
  const extra = () => items().length - shown().length;
  return {
    shown,
    bind: (el: HTMLElement) => { list = el; },
    more: () => (
      <Show when={extra() > 0}>
        <button type="button" class="prop-row prop-btn show-more" data-testid="show-more"
          ref={button} onClick={() => setOpen(true)}>
          <ChevronDownIcon />Show {extra()} more
        </button>
      </Show>
    ),
  };
}
