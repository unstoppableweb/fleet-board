import { createSignal, Show, type Component, type ComponentProps, type JSX } from "solid-js";
import { tokenTableSettled } from "../safeLinks";
import { Button } from "../ui/Button";
import { lazySection, showFull } from "./lazySection";
import type { ItemFieldsSection as Full } from "./ItemFields";

type SectionProps = ComponentProps<typeof Full>;
type Props = Omit<SectionProps, "startAdding">;

export const ItemFieldsShell = shell("fields", "Fields", "field-add", "Add field",
  () => Promise.all([import("./ItemFields"), tokenTableSettled()]).then(([module]) => module.default));
export const LinksShell = shell("links", "Links", "link-add", "Add link", () => import("./ItemLinks").then((module) => module.default));
export const PullRequestsShell = shell("prs", "Pull requests", "pr-open", "Add PR", () => import("./ItemLinks").then((module) => module.PullRequestsSection));

function shell(kind: "fields" | "links" | "prs", title: string, buttonTestid: string, action: string, load: () => Promise<Component<SectionProps>>): Component<Props> {
  const section = lazySection(load, `the ${title.toLowerCase()}`);
  const Loaded = section.Full;
  const heading = `item-${kind}-head`;
  const prefix = kind === "prs" ? "pr" : kind;
  return (props): JSX.Element => {
    const [adding, setAdding] = createSignal(false);
    let button: HTMLButtonElement | undefined;
    const count = (): number => {
      props.track();
      const store = props.controller.store;
      if (kind === "links") return store.links.length;
      if (kind === "prs") return store.card?.pull_requests?.length ?? 0;
      return Object.keys(store.card?.fields ?? {}).length;
    };
    const frozen = (): boolean => {
      props.track();
      return props.controller.reloading;
    };
    const full = showFull(section, {
      needed: () => adding() || count() > 0,
      item: () => {
        props.track();
        return props.controller.store.card?.id ?? null;
      },
      button: () => button,
      buttonTestid,
    }, adding);
    return (
      <Show when={full()} fallback={
        <section class="item-section" aria-labelledby={heading} data-testid={kind === "links" ? undefined : `${prefix}-section`}>
          <div class="section-head">
            <h3 id={heading}>
              {title}{kind !== "links" && <> <span class="muted" data-testid={`${prefix}-count`}>{count()}</span></>}
            </h3>
            <span class="spacer" />
            <Button
              variant="secondary"
              size="sm"
              testid={buttonTestid}
              disabled={kind === "fields" && frozen()}
              aria-expanded={kind === "prs" ? false : undefined}
              ref={(el) => {
                button = el;
                el.addEventListener("pointerenter", section.preload);
                el.addEventListener("focus", section.preload);
              }}
              onClick={() => setAdding(true)}
            >
              {action}
            </Button>
          </div>
        </section>
      }>
        <Loaded controller={props.controller} track={props.track} write={props.write} startAdding={adding()} />
      </Show>
    );
  };
}
