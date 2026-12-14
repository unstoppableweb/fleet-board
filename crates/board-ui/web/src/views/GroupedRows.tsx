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
  label: (id: string, card: ItemCard) => Label | undefined;
  now: () => number;
  board?: (card: ItemCard) => { slug: string; name: string } | undefined;
  status?: (card: ItemCard) => { name: string; color?: string | undefined; note?: string | undefined } | undefined;
  testid?: string;
  closed?: ReadonlySet<string>;
  onToggle?: (closed: ReadonlySet<string>) => void;
  onSelect?: (card: ItemCard) => void;
  open?: (card: ItemCard) => void;
  window?: (group: RowGroup<Row>, row: (item: Row, position: () => RowPosition) => JSX.Element) => JSX.Element;
  footer?: (group: RowGroup<Row>) => JSX.Element;
}): JSX.Element {
  const today = todaySignal();
  const groups = createMemo(() => new Map(props.groups.map((group) => [group.id, group])));
  const [localClosed, setLocalClosed] = createSignal<ReadonlySet<string>>(new Set());
  const closed = () => props.closed ?? localClosed();
  const toggle = (id: string): void => {
    const next = new Set(closed());
    if (!next.delete(id)) next.add(id);
    (props.onToggle ?? setLocalClosed)(next);
  };
  const row = (group: RowGroup<Row>, findCard: () => ItemCard | undefined, position?: () => RowPosition): JSX.Element => {
    const grid = position !== undefined;
    return (
      <Show when={findCard()}>
        {(card) => {
          const board = () => props.board?.(card());
          const status = () => props.status?.(card());
          const ref = () => {
            const b = board();
            return b ? `${b.slug}#${card().number}` : `#${card().number}`;
          };
          const link = (
            <a
              class="grouped-row"
              href={props.href(card())}
              data-testid="grouped-row"
              data-ref={ref()}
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
              <span class="grouped-ref" title={board() ? ref() : undefined}>
                <Show when={board()}>
                  {(b) => (
                    <>
                      <span class="board-chip" data-testid="board-chip" title={redactText(b().name)}>
                        {b().slug}
                      </span>
                      {" "}
                    </>
                  )}
                </Show>
                <span>#{card().number}</span>
              </span>
              {" "}
              <StatusGlyph category={group.category} color={status()?.color ?? group.color} label={redactText(status()?.name ?? group.name)} />
              {" "}
              <span class="grouped-title">{redactText(card().title)}</span>
              {" "}
              <Show when={status()?.note}>
                {(note) => (
                  <>
                    <span class="status-note" data-testid="status-note" title={redactText(note())}>
                      {redactText(note())}
                    </span>
                    {" "}
                  </>
                )}
              </Show>
              <span class="grouped-labels">
                <For each={card().labels ?? []}>
                  {(id) => (
                    <Show when={props.label(id, card())}>
                      {(label) => (
                        <>
                          <LabelChip label={label()} />
                          {" "}
                        </>
                      )}
                    </Show>
                  )}
                </For>
              </span>
              {" "}
              <span class="grouped-owner">
                <Show when={card().owner}>{(owner) => redactText(`@${owner().name}`)}</Show>
              </span>
              {" "}
              <Show when={card().kind === "project"}>
                <>
                  <span class="grouped-progress">{card().open_task_count ?? 0}/{card().task_count ?? 0} open</span>
                  {" "}
                </>
              </Show>
              <span class="grouped-date" title={card().due ? (card().kind === "project" ? "Target date" : "Due date") : card().kind === "task" ? "Updated" : undefined}>
                <Show when={card().due} fallback={card().kind === "task" ? ago(card().updated_at, props.now()) : ""}>
                  {(due) => dueLabel(due(), today())}
                </Show>
              </span>
            </a>
          );
          return (
            <li
              role={grid ? "row" : undefined}
              aria-selected={position?.().selected}
              aria-rowindex={position ? position().index + 1 : undefined}
              style={position ? { top: `${position().top}px` } : undefined}
            >
              {grid ? <div role="gridcell">{link}</div> : link}
            </li>
          );
        }}
      </Show>
    );
  };
  const plainRows = (group: RowGroup<Row>): JSX.Element => {
    const cards = createMemo(() => {
      const byId = new Map<string, ItemCard>();
      for (const item of group.rows) {
        const card = props.card(item);
        if (card !== undefined) byId.set(card.id, card);
      }
      return byId;
    });
    return (
      <ul class="grouped-rows">
        <For each={[...cards().keys()]}>{(itemId) => row(group, () => cards().get(itemId))}</For>
      </ul>
    );
  };
  return (
    <div class="grouped-list" data-testid={props.testid}>
      <For each={[...groups().keys()]}>
        {(statusId) => (
          <Show when={groups().get(statusId)}>
            {(current) => {
              const group: RowGroup<Row> = {
                id: statusId,
                get name() { return current().name; },
                get category() { return current().category; },
                get color() { return current().color; },
                get rows() { return current().rows; },
                get count() { return current().count; },
              };
              return (
                <section class="grouped" data-testid="grouped-group" data-status={statusId} aria-label={redactText(group.name)}>
                  <h3 class="grouped-head">
                    <button type="button" class="grouped-toggle" data-testid="grouped-toggle" aria-expanded={!closed().has(statusId)} onClick={() => toggle(statusId)}>
                      <span class="grouped-chevron">
                        <ChevronDownIcon />
                      </span>
                      <StatusGlyph category={group.category} color={group.color} />
                      <span class="grouped-name">{redactText(group.name)}</span>
                      {" "}
                      <span class="grouped-count" data-testid="grouped-count">
                        {group.count ?? group.rows.length}
                      </span>
                    </button>
                  </h3>
                  <Show when={!closed().has(statusId)}>
                    {props.window ? props.window(group, (item, position) => row(group, () => props.card(item), position)) : plainRows(group)}
                    {props.footer?.(group)}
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
