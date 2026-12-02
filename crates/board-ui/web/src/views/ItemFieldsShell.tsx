// The item panel's light "Fields" section (the ItemPanel headroom):
// in the panel's chunk, the heading and "Add field" of an
// item with no free-form field, which is what most opens show. The full
// section (`ItemFields.tsx`: the rows, their editors, the add form) is a lazy
// chunk, loaded when the item has a field or when the viewer chooses "Add
// field" (which then opens the form). The markup and test ids are the full
// section's, so nothing moves when it takes over (`lazySection.ts`).
import { createSignal, Show, type ComponentProps, type JSX } from "solid-js";
import { tokenTableSettled } from "../safeLinks";
import { Button } from "../ui/Button";
import { lazySection, showFull } from "./lazySection";
import type { ItemFieldsSection as Full } from "./ItemFields";

type Props = Omit<ComponentProps<typeof Full>, "startAdding">;

const section = lazySection<ComponentProps<typeof Full>>(() => Promise.all([import("./ItemFields"), tokenTableSettled()]).then(([m]) => m.default), "the fields");
const LazyItemFields = section.Full;

export function ItemFieldsShell(p: Props): JSX.Element {
  const [adding, setAdding] = createSignal(false);
  let button: HTMLButtonElement | undefined;
  const count = (): number => {
    p.track();
    return Object.keys(p.controller.store.card?.fields ?? {}).length;
  };
  const frozen = (): boolean => {
    p.track();
    return p.controller.reloading;
  };
  const full = showFull(
    section,
    {
      needed: () => adding() || count() > 0,
      item: () => {
        p.track();
        return p.controller.store.card?.id ?? null;
      },
      button: () => button,
      buttonTestid: "field-add",
    },
    adding,
  );
  return (
    <Show
      when={full()}
      fallback={
        <section class="item-section" aria-labelledby="item-fields-head" data-testid="fields-section">
          <div class="section-head">
            <h3 id="item-fields-head">
              Fields <span class="muted" data-testid="fields-count">{count()}</span>
            </h3>
            <span class="spacer" />
            <Button
              variant="secondary"
              size="sm"
              testid="field-add"
              disabled={frozen()}
              ref={(el) => {
                button = el;
                el.addEventListener("pointerenter", section.preload);
                el.addEventListener("focus", section.preload);
              }}
              onClick={() => setAdding(true)}
            >
              Add field
            </Button>
          </div>
        </section>
      }
    >
      {/* Props one by one: a spread would pull Solid's mergeProps into the entry. */}
      <LazyItemFields controller={p.controller} track={p.track} write={p.write} startAdding={adding()} />
    </Show>
  );
}
