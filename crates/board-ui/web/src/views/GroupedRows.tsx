// A list of task rows grouped by status (the project page's Tasks tab; a
// list view can reuse it): each group a collapsible header with its count,
// each row the ref, status, title, labels, owner and date (due, else last
// update). A row is a link, so a click or Enter opens the task's page.
// Agent-written text is text, never HTML, and shows no sign-in token.
import { createMemo, createSignal, For, Show, type JSX } from "solid-js";
import type { ItemCard, Label, StatusCategory } from "../api/types";
import { dueLabel, todaySignal } from "../due";
import { redactText } from "../safeLinks";
import { ago } from "../time";
import { ChevronDownIcon } from "../ui/icons";
import { StatusGlyph } from "../ui/StatusGlyph";
import { LabelChip } from "./Card";
import "../styles/grouped-rows.css";

export interface RowGroup {
  /** The status's id. */
  id: string;
  name: string;
  category: StatusCategory | string;
  color?: string | undefined;
  rows: readonly ItemCard[];
}

export function GroupedRows(props: {
  groups: readonly RowGroup[];
  href: (card: ItemCard) => string;
  label: (id: string) => Label | undefined;
  now: () => number;
  testid?: string;
}): JSX.Element {
  const today = todaySignal();
  const groups = createMemo(() => new Map(props.groups.map((group) => [group.id, group])));
  const [closed, setClosed] = createSignal<ReadonlySet<string>>(new Set());
  const toggle = (id: string): void => {
    const next = new Set(closed());
    if (!next.delete(id)) next.add(id);
    setClosed(next);
  };
  return (
    <div class="grouped-list" data-testid={props.testid}>
      <For each={[...groups().keys()]}>
        {(statusId) => (
          <Show when={groups().get(statusId)}>
            {(group) => {
              const cards = createMemo(() => new Map(group().rows.map((card) => [card.id, card])));
              return (
                <section class="grouped" data-testid="grouped-group" data-status={statusId} aria-label={redactText(group().name)}>
                  <h3 class="grouped-head">
                    <button type="button" class="grouped-toggle" data-testid="grouped-toggle" aria-expanded={!closed().has(statusId)} onClick={() => toggle(statusId)}>
                      <span class="grouped-chevron">
                        <ChevronDownIcon />
                      </span>
                      <StatusGlyph category={group().category} color={group().color} />
                      <span class="grouped-name">{redactText(group().name)}</span>
                      <span class="grouped-count" data-testid="grouped-count">
                        {group().rows.length}
                      </span>
                    </button>
                  </h3>
                  <Show when={!closed().has(statusId)}>
                    <ul class="grouped-rows">
                      <For each={[...cards().keys()]}>
                        {(itemId) => (
                          <Show when={cards().get(itemId)}>
                            {(card) => (
                              <li>
                                <a class="grouped-row" href={props.href(card())} data-testid="grouped-row" data-ref={`#${card().number}`}>
                                  <span class="grouped-ref">#{card().number}</span>
                                  <StatusGlyph category={group().category} color={group().color} label={redactText(group().name)} />
                                  <span class="grouped-title">{redactText(card().title)}</span>
                                  <span class="grouped-labels">
                                    <For each={card().labels ?? []}>{(id) => <Show when={props.label(id)}>{(label) => <LabelChip label={label()} />}</Show>}</For>
                                  </span>
                                  <span class="grouped-owner">
                                    <Show when={card().owner}>{(owner) => redactText(`@${owner().name}`)}</Show>
                                  </span>
                                  <span class="grouped-date" title={card().due ? "Due date" : "Updated"}>
                                    <Show when={card().due} fallback={ago(card().updated_at, props.now())}>{(due) => dueLabel(due(), today())}</Show>
                                  </span>
                                </a>
                              </li>
                            )}
                          </Show>
                        )}
                      </For>
                    </ul>
                  </Show>
                </section>
              );
            }}
          </Show>
        )}
      </For>
    </div>
  );
}
