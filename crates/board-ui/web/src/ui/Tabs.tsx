// Tabs (docs/design/interaction.md): peer views in one stable context (the
// board's Tasks and Projects). The selected tab is shown by a segment fill,
// never by weight; arrow keys, Home and End move between tabs (roving
// focus) and select them.
import { For, Show, type JSX } from "solid-js";
import { uid } from "./ids";
import "./tabs.css";

export interface Tab {
  id: string;
  label: string;
  count?: number;
}

/** A tab's and its panel's element ids under a Tabs `id`: the panel is `role="tabpanel"`, `id={panel}`, `aria-labelledby={tab}`. */
export function tabIds(base: string, tabId: string): { tab: string; panel: string } {
  return { tab: `${base}-tab-${tabId}`, panel: `${base}-panel-${tabId}` };
}

/**
 * `id` names the tabs, so the caller can wire each panel (`tabIds(id, tab)`); with it the
 * tabs point at their panels (`aria-controls`).
 */
export function Tabs(props: { tabs: readonly Tab[]; value: string; onChange: (id: string, keyboard: boolean) => void; label: string; id?: string; testid?: string }): JSX.Element {
  const base = props.id ?? uid("tabs");
  const els = new Map<string, HTMLButtonElement>();
  const select = (tabId: string, keyboard: boolean): void => {
    props.onChange(tabId, keyboard);
    els.get(tabId)?.focus();
  };
  const onKeyDown = (e: KeyboardEvent): void => {
    const at = props.tabs.findIndex((tab) => tab.id === props.value);
    const n = props.tabs.length;
    if (n === 0) return;
    const to = e.key === "ArrowRight" ? (at + 1) % n : e.key === "ArrowLeft" ? (at - 1 + n) % n : e.key === "Home" ? 0 : e.key === "End" ? n - 1 : -1;
    if (to < 0) return;
    e.preventDefault();
    select((props.tabs[to] as Tab).id, true);
  };
  return (
    <div class="ui-tabs" role="tablist" aria-label={props.label} data-testid={props.testid} onKeyDown={onKeyDown}>
      <For each={props.tabs}>
        {(tab) => (
          <button
            ref={(el) => els.set(tab.id, el)}
            type="button"
            role="tab"
            id={tabIds(base, tab.id).tab}
            aria-controls={props.id === undefined ? undefined : tabIds(base, tab.id).panel}
            class="ui-tab"
            aria-selected={props.value === tab.id}
            tabindex={props.value === tab.id ? 0 : -1}
            onClick={() => select(tab.id, false)}
          >
            {tab.label}
            <Show when={tab.count !== undefined}>
              <span class="ui-tab-count">{tab.count}</span>
            </Show>
          </button>
        )}
      </For>
    </div>
  );
}
