// The item panel's light "Waiting on" section (the ItemPanel split):
// in the panel's chunk, the heading and "Ask…" of a task
// that waits on no one, which is what most opens show. The full section
// (`WaitingSection.tsx`: the wait, the reply, the question forms, the Ask
// form) is a lazy chunk, loaded when the task waits, when a form or a reply
// draft of it was left open (`waitingState.ts`), or when the viewer chooses
// "Ask…" (which then opens the Ask form). Pointing at or focusing "Ask…"
// starts the load, so the form usually opens at once. The markup and test
// ids are the full section's, so nothing moves when it takes over.
import { createMemo, createSignal, Show, type ComponentProps, type JSX } from "solid-js";
import type { ItemCard } from "../api/types";
import { Button } from "../ui/Button";
import { lazyPanel } from "./lazy";
import { panelForms, replyDrafts } from "./waitingState";
import type { WaitingSection as Full } from "./WaitingSection";

type Props = Omit<ComponentProps<typeof Full>, "startAsking">;

const load = (): Promise<typeof Full> => import("./WaitingSection").then((m) => m.WaitingSection);
const LazyWaitingSection = lazyPanel(load, "the wait");

export function WaitingShell(p: Props): JSX.Element {
  const [asked, setAsked] = createSignal(false);
  const card = (): ItemCard | null => {
    p.track();
    return p.controller.store.card;
  };
  const frozen = (): boolean => {
    p.track();
    return p.controller.reloading;
  };
  const readOnly = (): boolean => p.readOnly === true || p.account !== "signed-in" || p.self === null;
  /** Whether the full section is needed now: a wait, a form or a reply draft left open, or Ask chosen. */
  const needed = (): boolean => {
    const c = card();
    if (asked() || c?.waiting_on) return true;
    const key = `${p.self ?? ""}\n${c?.id ?? ""}`;
    return panelForms.has(key) || replyDrafts.has(key);
  };
  /**
   * Once shown, the full section stays for this item, so nothing it holds is
   * dropped: a wait that clears while its "Ask someone else…" form is open
   * keeps the form and the question typed in it (PR #137 review run 1).
   * Another item starts light again.
   */
  let shownFor: string | null = null;
  const full = createMemo((): boolean => {
    const id = card()?.id ?? null;
    if (shownFor !== null && shownFor === id) return true;
    if (!needed()) return false;
    shownFor = id;
    return true;
  });
  const preload = (): void => void load().catch(() => undefined);
  return (
    <Show
      when={full()}
      fallback={
        <Show when={!readOnly()}>
          <section class="item-section" aria-labelledby="item-waiting-head" data-testid="waiting-section" data-waiting="false">
            <div class="section-head">
              <h3 id="item-waiting-head">Waiting on</h3>
              <span class="spacer" />
              <Button
                variant="secondary"
                size="sm"
                testid="waiting-ask"
                disabled={frozen()}
                ref={(el) => {
                  el.addEventListener("pointerenter", preload);
                  el.addEventListener("focus", preload);
                }}
                onClick={() => setAsked(true)}
              >
                Ask…
              </Button>
            </div>
          </section>
        </Show>
      }
    >
      {/* Props one by one: a spread would pull Solid's mergeProps into the entry. */}
      <LazyWaitingSection
        access={p.access}
        controller={p.controller}
        track={p.track}
        write={p.write}
        beginWrite={p.beginWrite}
        agents={p.agents}
        self={p.self}
        account={p.account}
        readOnly={p.readOnly}
        now={p.now}
        directory={p.directory}
        openAttachment={p.openAttachment}
        features={p.features}
        startAsking={asked()}
      />
    </Show>
  );
}
