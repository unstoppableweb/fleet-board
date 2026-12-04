// A list of task rows grouped by status (the project page's Tasks tab; a
// list view can reuse it): each group a collapsible header with its count,
// each row the ref, status, title, labels, owner and date (due, else last
// update). A row is a link, so a click or Enter opens the task's page.
// Agent-written text is text, never HTML, and shows no sign-in token.
import { createSignal, For, Show, type JSX } from "solid-js";
import type { ItemCard, Label, StatusCategory } from "../api/types";
import { dueLabel, todaySignal } from "../due";
import { redactText } from "../safeLinks";
import { ago } from "../time";
import { ChevronDownIcon } from "../ui/icons";
import { StatusGlyph } from "../ui/StatusGlyph";
import { LabelChip } from "./Card";
import "../styles/grouped-rows.css";

export interface RowGroup<Row = ItemCard> {
  /** The status's id. */
  id: string;
  name: string;
  category: StatusCategory | string;
  color?: string | undefined;
  rows: readonly Row[];
  count?: string | number;
}

interface RowPosition {
  index: number;
  top: number;
  selected: boolean;
  tabIndex: number;
}

export function GroupedRows<Row>(props: {
  groups: readonly RowGroup<Row>[];
  card: (row: Row) => ItemCard | undefined;
  href: (card: ItemCard) => string;
  label: (id: string) => Label | undefined;
  now: () => number;
  testid?: string;
  closed?: ReadonlySet<string>;
  onToggle?: (closed: ReadonlySet<string>) => void;
  onSelect?: (card: ItemCard) => void;
  open?: (card: ItemCard) => void;
  window?: (group: RowGroup<Row>, row: (item: Row, position: () => RowPosition) => JSX.Element) => JSX.Element;
  footer?: (group: RowGroup<Row>) => JSX.Element;
}): JSX.Element {
  const today = todaySignal();
  const [localClosed, setLocalClosed] = createSignal<ReadonlySet<string>>(new Set());
  const closed = () => props.closed ?? localClosed();
  const toggle = (id: string): void => {
    const next = new Set(closed());
    if (!next.delete(id)) next.add(id);
    (props.onToggle ?? setLocalClosed)(next);
  };
  const row = (group: RowGroup<Row>, item: Row, position?: () => RowPosition): JSX.Element => {
    const grid = position !== undefined;
    return (
      <Show when={props.card(item)}>
        {(card) => (
          <li
            role={grid ? "row" : undefined}
            aria-selected={position?.().selected}
            aria-rowindex={position ? position().index + 1 : undefined}
            style={position ? { top: `${position().top}px` } : undefined}
          >
            <div role={grid ? "gridcell" : undefined}>
              <a
                class="grouped-row"
                href={props.href(card())}
                data-testid="grouped-row"
                data-ref={`#${card().number}`}
                data-task={grid ? card().id : undefined}
                aria-keyshortcuts={grid ? "Enter Space" : undefined}
                tabIndex={position?.().tabIndex}
                onFocus={props.onSelect ? () => props.onSelect?.(card()) : undefined}
                onClick={(event) => {
                  if (!props.open || event.defaultPrevented || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
                  event.preventDefault();
                  event.currentTarget.focus({ preventScroll: true });
                  props.open(card());
                }}
              >
                <span class="grouped-ref">#{card().number}</span>
                <StatusGlyph category={group.category} color={group.color} label={redactText(group.name)} />
                <span class="grouped-title">{redactText(card().title)}</span>
                <span class="grouped-labels">
                  <For each={card().labels ?? []}>{(id) => <Show when={props.label(id)}>{(label) => <LabelChip label={label()} />}</Show>}</For>
                </span>
                <span class="grouped-owner">{card().owner ? redactText(`@${card().owner?.name}`) : ""}</span>
                <Show when={card().kind === "project"}>
                  <span class="grouped-progress">{card().open_task_count ?? 0}/{card().task_count ?? 0} open</span>
                </Show>
                <span class="grouped-date" title={card().due ? (card().kind === "project" ? "Target date" : "Due date") : card().kind === "task" ? "Updated" : undefined}>
                  {card().due ? dueLabel(card().due, today()) : card().kind === "task" ? ago(card().updated_at, props.now()) : ""}
                </span>
              </a>
            </div>
          </li>
        )}
      </Show>
    );
  };
  return (
    <div class="grouped-list" data-testid={props.testid}>
      <For each={props.groups}>
        {(group) => (
          <section class="grouped" data-testid="grouped-group" data-status={group.id} aria-label={redactText(group.name)}>
            <h3 class="grouped-head">
              <button type="button" class="grouped-toggle" data-testid="grouped-toggle" aria-expanded={!closed().has(group.id)} onClick={() => toggle(group.id)}>
                <span class="grouped-chevron">
                  <ChevronDownIcon />
                </span>
                <StatusGlyph category={group.category} color={group.color} />
                <span class="grouped-name">{redactText(group.name)}</span>
                <span class="grouped-count" data-testid="grouped-count">
                  {group.count ?? group.rows.length}
                </span>
              </button>
            </h3>
            <Show when={!closed().has(group.id)}>
              {props.window ? props.window(group, (item, position) => row(group, item, position)) : (
                <ul class="grouped-rows">
                  <For each={group.rows}>{(item) => row(group, item)}</For>
                </ul>
              )}
              {props.footer?.(group)}
            </Show>
          </section>
        )}
      </For>
    </div>
  );
}
