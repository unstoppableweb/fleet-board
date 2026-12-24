// Keep long lists short while leaving every row reachable.
import { createSignal, Show, type Accessor, type JSX } from "solid-js";
import { ChevronDownIcon, ChevronUpIcon } from "../ui/icons";

export const GUTTER_LIST_CAP = 5;

export function capped<T>(items: Accessor<readonly T[]>): {
  shown: Accessor<readonly T[]>;
  more: () => JSX.Element;
} {
  const [open, setOpen] = createSignal(false);
  const extra = (): number => items().length - GUTTER_LIST_CAP;
  return {
    shown: () => open() || extra() <= 0 ? items() : items().slice(0, GUTTER_LIST_CAP),
    more: () => (
      <Show when={extra() > 0}>
        <button type="button" class="prop-row prop-btn show-more" data-testid="show-more"
          aria-expanded={open()} onClick={() => setOpen(!open())}>
          <Show when={open()} fallback={<ChevronDownIcon />}><ChevronUpIcon /></Show>
          {open() ? "Show less" : `Show ${extra()} more`}
        </button>
      </Show>
    ),
  };
}
