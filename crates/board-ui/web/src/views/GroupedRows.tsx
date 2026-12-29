// A list of task rows grouped by status (the project page's Tasks tab; a
// list view can reuse it): each group a collapsible header with its count,
// each row the ref, status, title, labels, owner and date (due, else last
// update). A row is a link, so a click or Enter opens the task's page.
// Agent-written text is text, never HTML, and shows no sign-in token.
import { boardMark } from "./BoardMark";
import { createMemo, createSignal, For, Show, type JSX } from "solid-js";
import type { ItemCard, Label, StatusCategory } from "../api/types";
import { dueLabel, todaySignal } from "../due";
import { redactParts, redactText } from "../safeLinks";
import { ago } from "../time";
import { ChevronDownIcon } from "../ui/icons";
import { StatusGlyph } from "../ui/StatusGlyph";
import { LabelChip, MilestoneBadge } from "./Card";
import "../styles/grouped-rows.css";

export interface RowGroup<Row = ItemCard> {
  /** The status's id. */
  id: string;
  name: string;
  category: StatusCategory | string;
  rowCategory?: (card: ItemCard) => StatusCategory | undefined;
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

export interface RowFields {
  boardSlug?: string | undefined;
  statusLabel?: string | undefined;
  title: string;
  note?: string | undefined;
  milestone?: string | undefined;
  labels: readonly Label[];
  owner?: string | undefined;
  progress?: string | undefined;
  date: string;
}

/** Filters composed row fields together with space separators between adjacent fields. */
export function composeRowFields(raw: RowFields & { number: number }): RowFields {
  const [note, , title] = raw.note ? redactParts([raw.note, " ", raw.title]) : [];
  const input = raw.note ? { ...raw, note, title: title ?? "" } : raw;
  const parts: string[] = [];
  const push = (text?: string): number => {
    if (text === undefined || text === "") return -1;
    if (parts.length > 0) parts.push(" ");
    return parts.push(text) - 1;
  };
  const boardIdx = push(input.boardSlug);
  push(`#${input.number}`);
  const statusIdx = push(input.statusLabel);
  const titleIdx = push(input.title);
  const noteIdx = push(input.note);
  const milestoneIdx = push(input.milestone);
  const labelIndices = input.labels.map((label) => push(label.name));
  const ownerIdx = push(input.owner);
  const progressIdx = push(input.progress);
  const dateIdx = push(input.date);
  const shown = redactParts(parts);
  const at = (i: number): string | undefined => (i >= 0 ? shown[i] : undefined);
  return {
    boardSlug: at(boardIdx),
    statusLabel: at(statusIdx),
    title: at(titleIdx) ?? input.title,
    note: at(noteIdx),
    milestone: at(milestoneIdx),
    labels: input.labels.map((label, i) => {
      const name = at(labelIndices[i]!) ?? label.name;
      return name === label.name ? label : { ...label, name };
    }),
    owner: at(ownerIdx),
    progress: at(progressIdx),
    date: at(dateIdx) ?? "",
  };
}

export function GroupedRows<Row>(props: {
  groups: readonly RowGroup<Row>[];
  card: (row: Row) => ItemCard | undefined;
  href: (card: ItemCard) => string;
  label: (id: string, card: ItemCard) => Label | undefined;
  now: () => number;
  board?: (card: ItemCard) => { slug: string; name: string; icon?: string; color?: string } | undefined;
  status?: (card: ItemCard) => { name: string; color?: string | undefined; note?: string | undefined } | undefined;
  testid?: string;
  milestones?: boolean;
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
          const fields = createMemo(() => {
            const c = card();
            const b = board();
            const st = status();
            const labels: Label[] = [];
            for (const id of c.labels ?? []) {
              const found = props.label(id, c);
              if (found !== undefined) labels.push(found);
            }
            const date = c.due ? dueLabel(c.due, today()) : c.kind === "task" ? ago(c.updated_at, props.now()) : "";
            return composeRowFields({
              boardSlug: b?.slug,
              number: c.number,
              statusLabel: st?.note ? undefined : st?.name ?? group.name,
              title: c.title,
              note: st?.note,
              milestone: props.milestones ? c.milestone?.name : undefined,
              labels,
              owner: c.owner ? `@${c.owner.name}` : undefined,
              progress: c.kind === "project" ? `${c.open_task_count ?? 0}/${c.task_count ?? 0} open` : undefined,
              date,
            });
          });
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
                      <span class="board-chip entity-label" data-testid="board-chip" title={redactText(b().name)}>
                        {boardMark({ id: card().board_id, ...b() })}<span>{fields().boardSlug ?? b().slug}</span>
                      </span>
                      {" "}
                    </>
                  )}
                </Show>
                <span>#{card().number}</span>
              </span>
              {" "}
              <StatusGlyph category={group.rowCategory?.(card()) ?? group.category} color={status()?.color ?? group.color} label={fields().statusLabel} />
              {" "}
              <span class="grouped-title">{fields().title}</span>
              {" "}
              <Show when={status()?.note}>
                <>
                  <span class="status-note" data-testid="status-note" title={fields().note ?? ""}>
                    {fields().note ?? ""}
                  </span>
                  {" "}
                </>
              </Show>
              <Show when={fields().milestone}>
                {(name) => (
                  <>
                    <MilestoneBadge name={name()} />
                    {" "}
                  </>
                )}
              </Show>
              <span class="grouped-labels">
                <For each={fields().labels}>
                  {(label) => (
                    <>
                      <LabelChip label={label} />
                      {" "}
                    </>
                  )}
                </For>
              </span>
              {" "}
              <span class="grouped-owner">
                <Show when={fields().owner}>{(owner) => owner()}</Show>
              </span>
              {" "}
              <Show when={card().kind === "project"}>
                <>
                  <span class="grouped-progress">{fields().progress}</span>
                  {" "}
                </>
              </Show>
              <span class="grouped-date" title={card().due ? (card().kind === "project" ? "Target date" : "Due date") : card().kind === "task" ? "Updated" : undefined}>
                {fields().date}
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
                get rowCategory() { return current().rowCategory; },
                get color() { return current().color; },
                get rows() { return current().rows; },
                get count() { return current().count; },
              };
              const name = createMemo(() => {
                for (const item of group.rows) {
                  const [masked = group.name] = redactParts([group.name, " ", props.card(item)?.title ?? ""]);
                  if (masked !== group.name) return masked;
                }
                return redactText(group.name);
              });
              return (
                <section class="grouped" data-testid="grouped-group" data-status={statusId} aria-label={name()}>
                  <h3 class="grouped-head">
                    <button type="button" class="grouped-toggle" data-testid="grouped-toggle" aria-expanded={!closed().has(statusId)} onClick={() => toggle(statusId)}>
                      <span class="grouped-chevron">
                        <ChevronDownIcon />
                      </span>
                      <StatusGlyph category={group.category} color={group.color} />
                      <span class="grouped-name">{name()}</span>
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
