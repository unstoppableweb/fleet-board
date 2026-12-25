// Keep long lists short while leaving every row reachable.
import { createEffect, createSignal, Show, type Accessor, type JSX } from "solid-js";
import { ChevronDownIcon } from "../ui/icons";

export const GUTTER_LIST_CAP = 5;

export function capped<T>(items: Accessor<readonly T[]>, keep?: Accessor<T | undefined>): {
  shown: Accessor<readonly T[]>;
  more: () => JSX.Element;
} {
  const [open, setOpen] = createSignal(false);
  const sliced = (): boolean => {
    const held = keep?.();
    return held !== undefined && items().indexOf(held) >= GUTTER_LIST_CAP;
  };
  if (keep) createEffect(() => { if (sliced()) setOpen(true); });
  const extra = (): number => open() || sliced() ? 0 : items().length - GUTTER_LIST_CAP;
  return {
    shown: () => extra() <= 0 ? items() : items().slice(0, GUTTER_LIST_CAP),
    more: () => (
      <Show when={extra() > 0}>
        <button type="button" class="prop-row prop-btn show-more" data-testid="show-more"
          onClick={() => setOpen(true)}>
          <ChevronDownIcon />Show {extra()} more
        </button>
      </Show>
    ),
  };
}
