// The item panel's light "Dependencies" section (the ItemPanel headroom):
// in the panel's chunk, the heading and Add of a task with
// no dependency and no dependent, which is what most opens show. The full
// section (`Dependencies.tsx`: the lists, the picker, the "Blocks" list) is
// a lazy chunk, loaded when the task has a dependency or a dependent, or
// when the viewer chooses Add (which then opens the form). The markup and
// test ids are the full section's, so nothing moves when it takes over
// (`lazySection.ts`).
import { createSignal, Show, type ComponentProps, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import { lazySection, showFull } from "./lazySection";
import type { DependenciesSection as Full } from "./Dependencies";
// The menu kit stays in the panel's static imports, as when this section was in
// the panel's chunk: the pickers of Relations and Dependencies draw on it, so it
// loads with the panel, not one request later. Without it the bundler splits
// Popover (which the hover card, `ActorCard`, also uses) out of the Menu chunk,
// and every preload list in the entry names one more file (+35 B on the first load).
import "../ui/Menu";

type Props = Omit<ComponentProps<typeof Full>, "startAdding">;

const section = lazySection<ComponentProps<typeof Full>>(() => import("./Dependencies").then((m) => m.default), "the dependencies");
const LazyDependencies = section.Full;

export function DependenciesShell(p: Props): JSX.Element {
  const [adding, setAdding] = createSignal(false);
  let button: HTMLButtonElement | undefined;
  const count = (): number => {
    p.track();
    return p.controller.store.dependencies.length;
  };
  const open = (): number => {
    p.track();
    return p.controller.store.card?.open_deps ?? 0;
  };
  const full = showFull(
    section,
    {
      needed: () => {
        p.track();
        return adding() || count() > 0 || p.controller.store.dependents.length > 0;
      },
      item: () => {
        p.track();
        return p.controller.store.card?.id ?? null;
      },
      button: () => button,
      buttonTestid: "dep-open",
    },
    adding,
  );
  return (
    <Show
      when={full()}
      fallback={
        <section class="item-section" aria-labelledby="item-deps-head" data-testid="deps-section">
          <div class="section-head">
            <h3 id="item-deps-head">
              Dependencies <span class="muted" data-testid="deps-count">{count()}</span>
            </h3>
            <Show when={open() > 0}>
              <span class="blocked-badge" data-testid="deps-blocked">
                blocked by {open()}
              </span>
            </Show>
            <span class="spacer" />
            <Button
              variant="secondary"
              size="sm"
              testid="dep-open"
              aria-expanded={false}
              ref={(el) => {
                button = el;
                el.addEventListener("pointerenter", section.preload);
                el.addEventListener("focus", section.preload);
              }}
              onClick={() => setAdding(true)}
            >
              Add
            </Button>
          </div>
        </section>
      }
    >
      {/* Props one by one: a spread would pull Solid's mergeProps into the entry. */}
      <LazyDependencies
        controller={p.controller}
        track={p.track}
        write={p.write}
        slug={p.slug}
        boardId={p.boardId}
        number={p.number}
        crossBoard={p.crossBoard}
        rpc={p.rpc}
        cap={p.cap}
        startAdding={adding()}
      />
    </Show>
  );
}
