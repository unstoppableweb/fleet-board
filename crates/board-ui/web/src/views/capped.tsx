// Keep long lists short while leaving every row reachable.
import { createMemo, createSignal, Show, type Accessor } from "solid-js";
import { ChevronDownIcon } from "../ui/icons";
import { keepListFocus } from "../ui/layers";

export const GUTTER_LIST_CAP = 5;

const rowKey = (row: unknown): unknown => row && typeof row === "object" && "id" in row ? row.id : row;
export function capped<T>(items: Accessor<readonly T[]>, keep?: Accessor<T | undefined>, key: (row: T) => unknown = rowKey) {
  const [open, setOpen] = createSignal(false);
  let expanded = false;
  const end = document.createComment("");
  let button: HTMLButtonElement | undefined;
  const shown = createMemo<readonly T[]>((before) => {
    const all = items();
    const active = document.activeElement;
    const list = end.previousElementSibling; // The marker stays after the list even without Show more.
    const at = Array.from(list?.children ?? []).findIndex((row) => row.contains(active));
    const next = at < 0 || at >= before.length ? -1 : all.findIndex((row) => key(row) === key(before[at]!));
    const held = keep?.();
    expanded ||= next >= GUTTER_LIST_CAP || (held !== undefined && all.indexOf(held) >= GUTTER_LIST_CAP);
    if (list && (at >= 0 || active === button)) {
      const index = active === button ? GUTTER_LIST_CAP : next < 0 ? at : next;
      keepListFocus(list, at, index, list.closest<HTMLElement>(".item-panel"));
    }
    return open() || expanded ? all : all.slice(0, GUTTER_LIST_CAP);
  }, []);
  const extra = () => items().length - shown().length;
  return {
    shown,
    more: () => (
      <>{end}<Show when={extra() > 0}>
        <button type="button" class="prop-row prop-btn show-more" data-testid="show-more"
          ref={button} onClick={() => setOpen(true)}>
          <ChevronDownIcon />Show {extra()} more
        </button>
      </Show></>
    ),
  };
}
