// A list capped at a few rows with "Show N more": the task page's
// gutter keeps its relationship lists short, as Linear's sidebar does.
import { createSignal, Show, type Accessor, type JSX } from "solid-js";

/**
 * The rows of `items` to show: the first `cap` until expanded, every row
 * without a cap. `hidden` is how many the cap holds back.
 */
export function capped<T>(items: Accessor<readonly T[]>, cap: Accessor<number | undefined>): { shown: Accessor<readonly T[]>; hidden: Accessor<number>; more: () => JSX.Element } {
  const [open, setOpen] = createSignal(false);
  // A cap only ever hides two or more rows: "Show 1 more" would save no space.
  const limit = (): number => {
    const most = cap();
    return most === undefined || open() || items().length <= most + 1 ? Number.POSITIVE_INFINITY : most;
  };
  const shown = (): readonly T[] => {
    const all = items();
    return all.length > limit() ? all.slice(0, limit()) : all;
  };
  const hidden = (): number => items().length - shown().length;
  const more = (): JSX.Element => (
    <Show when={hidden() > 0}>
      <button type="button" class="tool show-more" data-testid="show-more" onClick={() => setOpen(true)}>
        Show {hidden()} more
      </button>
    </Show>
  );
  return { shown, hidden, more };
}
