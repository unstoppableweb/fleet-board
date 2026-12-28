import { createComputed, createEffect, createMemo, createSignal, mapArray, on, onCleanup, onMount, Show, For, type JSX } from "solid-js";
import type { ItemCard, Label, Status, StatusCategory } from "../api/types";
import { itemHash } from "../route";
import { redactText } from "../safeLinks";
import { readPreference, writePreference } from "../settings";
import { Button } from "../ui/Button";
import { registerShortcut } from "../ui/shortcuts";
import { minuteNow } from "./clock";
import { HEX, OVERSCAN, type BoardCtx } from "./context";
import { GroupedRows, type RowGroup } from "./GroupedRows";
import "../styles/list-view.css";

const ROW_HEIGHT = 44;
type RowOrder = { rows: readonly string[] };

export interface ListGroup extends RowGroup<string> {
  rowOrder: () => RowOrder;
  readonly count: string | number;
}

export interface GroupedListHandle {
  focusItem: (id: string) => boolean;
}

export function GroupedList(props: {
  viewKey: string;
  ariaLabel: string;
  groups: () => readonly ListGroup[];
  card: (id: string) => ItemCard | undefined;
  label: (id: string, card: ItemCard) => Label | undefined;
  href: (card: ItemCard) => string;
  open: (card: ItemCard) => void;
  groupOf: (id: string) => string | undefined;
  board?: (card: ItemCard) => { slug: string; name: string } | undefined;
  status?: (card: ItemCard) => { name: string; color?: string | undefined; note?: string | undefined } | undefined;
  keepEmpty: (id: string) => boolean;
  footer?: (group: ListGroup) => JSX.Element;
  onOrder: (order: (() => Iterable<string>) | undefined) => void;
  item: () => string | number | null;
  keyboard: () => boolean;
  groupJump?: boolean;
  fallbackToLayout?: boolean;
  onApi?: (api: GroupedListHandle | undefined) => void;
  empty?: JSX.Element;
}): JSX.Element {
  const { viewKey } = props;
  const saved = readPreference(viewKey).closed;
  const [closed, setClosed] = createSignal<ReadonlySet<string>>(new Set(Array.isArray(saved) ? saved.filter((id) => typeof id === "string") : []));
  const [selected, setSelected] = createSignal<string>();
  const [viewport, setViewport] = createSignal({ top: 0, height: 0 });
  let scroll!: HTMLDivElement;
  let layout: Element | null | undefined;
  let rowFocus: HTMLElement | undefined;
  let opener: HTMLElement | undefined;
  let focusEpoch = 0;
  createComputed(on(props.item, (item, before) => {
    if (item !== null && before === null) opener = rowFocus;
  }));
  const refresh = (): void => { setViewport({ top: scroll.scrollTop, height: scroll.clientHeight }); };
  onMount(() => {
    layout = scroll.closest(".app")?.querySelector(".view-toggle");
    const observer = new ResizeObserver(refresh);
    observer.observe(scroll);
    if (scroll.firstElementChild) observer.observe(scroll.firstElementChild);
    const focusIn = ({ target }: FocusEvent): void => {
      focusEpoch += 1;
      rowFocus = target instanceof HTMLElement && target.matches("[data-task], .grouped-toggle, .list-more") && scroll.contains(target) ? target : undefined;
    };
    const focusOut = ({ target }: FocusEvent): void => {
      if (target !== rowFocus) return;
      const at = focusEpoch;
      queueMicrotask(() => { if (at === focusEpoch && document.activeElement !== target) rowFocus = undefined; });
    };
    document.addEventListener("focusin", focusIn);
    scroll.addEventListener("focusout", focusOut);
    onCleanup(() => {
      observer.disconnect();
      document.removeEventListener("focusin", focusIn);
      scroll.removeEventListener("focusout", focusOut);
    });
  });

  const visible = createMemo(() => props.groups().filter((group) => group.rows.length || props.keepEmpty(group.id)));
  const expanded = createMemo(() => visible().filter((group) => !closed().has(group.id)));
  function* order(): Iterable<string> {
    for (const group of expanded()) yield* group.rows;
  }
  props.onOrder(order);
  onCleanup(() => props.onOrder(undefined));
  const sizes = mapArray(expanded, (group) => createMemo(() => group.rows.length));
  createEffect(() => {
    for (const size of sizes()) size();
    refresh();
  });
  const rowElement = (id: string): HTMLElement | null => scroll.querySelector<HTMLElement>(`[data-task="${CSS.escape(id)}"]`);
  const focusRow = (id: string): void => {
    setSelected(id);
    const at = focusEpoch;
    queueMicrotask(() => { if (at === focusEpoch && scroll.isConnected) rowElement(id)?.focus(); });
  };
  const focusItem = (id: string): boolean => {
    const groupId = props.groupOf(id);
    const group = groupId === undefined ? undefined : expanded().find((entry) => entry.id === groupId);
    if (group === undefined || !group.rowOrder().rows.includes(id)) return false;
    setSelected(id);
    const focusVisible = (el: HTMLElement | null): boolean => {
      if (!el?.isConnected) return false;
      el.scrollIntoView({ block: "nearest", inline: "nearest" });
      el.focus({ preventScroll: true });
      return true;
    };
    if (focusVisible(rowElement(id))) return true;
    const at = focusEpoch;
    queueMicrotask(() => {
      if (at === focusEpoch && scroll.isConnected) focusVisible(rowElement(id));
    });
    return true;
  };
  props.onApi?.({ focusItem });
  onCleanup(() => props.onApi?.(undefined));
  let previous: { id: string; group: string; order: RowOrder; rows: readonly string[] } | undefined;
  const reconcileRowFocus = (leaving = false): void => {
    if (!leaving && props.item() !== null) return;
    const back = !leaving && opener?.isConnected === false ? opener.dataset.task : undefined;
    opener = undefined;
    const shown = expanded();
    const first = () => shown.find((group) => group.rows.length)?.rows[0];
    const id = back ?? selected() ?? (rowFocus?.isConnected === false ? first() : undefined);
    let target: () => HTMLElement | null | undefined;
    if (leaving) {
      target = () => layout?.querySelector<HTMLElement>('button[aria-pressed="true"]');
    } else if (id === undefined) {
      previous = undefined;
      target = () => scroll;
    } else {
      const groupId = props.groupOf(id);
      const group = shown.find((entry) => entry.id === groupId);
      const current = group?.rowOrder();
      if (group !== undefined && current?.rows.includes(id)) {
        setSelected(id);
        const before = previous;
        const rows = before && (before.order === current ||
          (before.group === group.id && before.rows.length === current.rows.length && before.rows.every((row, index) => row === current.rows[index])))
          ? before.rows : current.rows.slice();
        previous = { id, group: group.id, order: current, rows };
        target = () => rowElement(id);
      } else if (back !== undefined && props.fallbackToLayout) {
        target = () => layout?.querySelector<HTMLElement>('button[aria-pressed="true"]');
        setSelected(undefined);
      } else {
        const before = previous?.id === id ? previous : undefined;
        const source = shown.find((entry) => entry.id === before?.group);
        const survivors = source && new Set(source.rows);
        const index = before?.rows.indexOf(id) ?? -1;
        const next = (before && survivors && (before.rows.find((row, at) => at > index && survivors.has(row)) ??
          before.rows.findLast((row, at) => at < index && survivors.has(row)))) ??
          (before && !visible().some((group) => group.id === before.group) ? first() : undefined);
        const header = before === undefined ? undefined : `[data-status="${CSS.escape(before.group)}"] .grouped-toggle`;
        target = next !== undefined ? () => rowElement(next) : () => (header && scroll.querySelector<HTMLElement>(header)) || scroll;
        setSelected(next);
      }
    }
    const active = document.activeElement;
    const rowWasFocused = rowFocus !== undefined && active === document.body;
    if (!(rowWasFocused || (leaving ? scroll.contains(active) : back !== undefined))) return;
    const at = focusEpoch;
    queueMicrotask(() => {
      if (at !== focusEpoch || document.activeElement !== document.body || !document.hasFocus()) return;
      const element = target();
      if (element?.isConnected) {
        element.scrollIntoView({ block: "nearest", inline: "nearest" });
        element.focus({ preventScroll: true });
      }
    });
  };
  createEffect(() => reconcileRowFocus());
  onCleanup(() => reconcileRowFocus(true));
  const move = (direction: number): void => {
    const ids = Array.from(order());
    const current = ids.indexOf(selected() ?? "");
    const next = ids[current < 0 ? (direction > 0 ? 0 : ids.length - 1) : Math.max(0, Math.min(ids.length - 1, current + direction))];
    if (next !== undefined) focusRow(next);
  };
  const navigationAvailable = (): boolean => {
    const active = document.activeElement;
    return props.keyboard() && sizes().some((size) => size() > 0) &&
      (active === document.body || scroll.contains(active) || active?.closest(".toolbar") != null);
  };
  for (const [key, direction] of [["j", 1], ["k", -1], ["ArrowDown", 1], ["ArrowUp", -1]] as const) {
    onCleanup(registerShortcut({
      id: `list.${key}`,
      key,
      scope: "board",
      label: direction > 0 ? "Next row" : "Previous row",
      when: navigationAvailable,
      run: () => move(direction),
    }));
  }
  if (props.groupJump) {
    for (const [id, key, label, direction] of [
      ["list.next-group", "Shift+J", "Next status group", 1],
      ["list.prev-group", "Shift+K", "Previous status group", -1],
    ] as const) {
      onCleanup(registerShortcut({
        id,
        key,
        scope: "board",
        label,
        when: () => props.keyboard() && rowFocus?.dataset.task !== undefined && rowFocus === document.activeElement,
        run: () => {
          const id = rowFocus?.dataset.task;
          if (id === undefined) return;
          const groupId = props.groupOf(id);
          const groups = expanded().filter((group) => group.rows.length > 0);
          const index = groups.findIndex((group) => group.id === groupId);
          const next = index < 0 ? undefined : groups[index + direction]?.rows[0];
          if (next !== undefined) focusRow(next);
        },
      }));
    }
  }

  return (
    <div class="board-list" role="region" aria-label={props.ariaLabel} tabIndex={-1} ref={scroll} onScroll={refresh} style={{ "--list-row-height": `${ROW_HEIGHT}px` }}>
      {props.empty}
      <GroupedRows
        testid="list-view"
        groups={visible()}
        card={props.card}
        label={props.label}
        board={props.board}
        status={props.status}
        now={minuteNow}
        href={props.href}
        open={props.open}
        closed={closed()}
        onToggle={(next) => { setClosed(next); writePreference(viewKey, { ...readPreference(viewKey), closed: [...next] }); }}
        onSelect={(card) => setSelected(card.id)}
        window={(group, render) => {
          const [list, setList] = createSignal<HTMLUListElement>();
          const pinned = createMemo(() => {
            const rows = group.rows;
            const id = selected();
            return id !== undefined && props.groupOf(id) === group.id ? rows.indexOf(id) : -1;
          });
          const range = createMemo(() => {
            const { top, height } = viewport();
            const length = group.rows.length;
            const startAt = top - (list()?.offsetTop ?? 0);
            const start = Math.min(length, Math.max(0, Math.floor(startAt / ROW_HEIGHT) - OVERSCAN));
            const end = Math.max(start, Math.min(length, Math.ceil((startAt + height) / ROW_HEIGHT) + OVERSCAN));
            return { start, end };
          });
          const visible = createMemo(() => {
            const { start, end } = range();
            const rows = group.rows.slice(start, end);
            const index = pinned();
            const selectedId = group.rows[index];
            if (selectedId !== undefined) {
              if (index < start) rows.unshift(selectedId);
              else if (index >= end) rows.push(selectedId);
            }
            return rows;
          });
          return (
            <Show when={group.rows.length > 0}>
              <ul
                class="grouped-rows list-window"
                ref={setList}
                role="grid"
                aria-label={redactText(group.name)}
                aria-rowcount={group.rows.length}
                style={{ "--list-rows": String(group.rows.length) }}
              >
                <For each={visible()}>{(id, offset) => render(id, () => {
                  const { start } = range();
                  const index = pinned();
                  const active = id === selected();
                  const row = active ? index : start + offset() - (index >= 0 && index < start ? 1 : 0);
                  return { index: row, top: row * ROW_HEIGHT, selected: active, tabIndex: row === (index < 0 ? start : index) ? 0 : -1 };
                })}</For>
              </ul>
            </Show>
          );
        }}
        footer={props.footer ? (group) => props.footer!(group as ListGroup) : undefined}
      />
    </div>
  );
}

export default function ListView(props: {
  ctx: BoardCtx;
  viewKey: string;
  statuses: () => readonly Status[];
  keepEmpty: (id: string) => boolean;
  onOrder: (order: (() => Iterable<string>) | undefined) => void;
  open: (number: number) => void;
  item: () => number | null;
  keyboard: () => boolean;
}): JSX.Element {
  const { ctx } = props;
  const groups = mapArray(props.statuses, (status): ListGroup => {
    const rowOrder = createMemo((): RowOrder => ({ rows: ctx.ids(status.id) }));
    return {
      id: status.id,
      name: status.name,
      category: status.category,
      color: status.color && HEX.test(status.color) ? status.color : undefined,
      rowOrder,
      get rows() { return rowOrder().rows; },
      get count() {
        ctx.view.column(status.id);
        const total = ctx.store.total(status.id);
        return ctx.filtering() ? `${rowOrder().rows.length}/${total}` : total;
      },
    };
  });
  return (
    <GroupedList
      viewKey={props.viewKey}
      ariaLabel={ctx.kind === "project" ? "Project list" : "Task list"}
      groups={groups}
      keepEmpty={(id) => {
        ctx.view.board();
        ctx.view.column(id);
        const { store } = ctx;
        return props.keepEmpty(id) || store.outOfSync || store.reloading || store.isStale(id) ||
          (ctx.filterHasMore?.(id) === undefined && (store.hasMore(id) || store.isLoading(id) || store.pageError(id)));
      }}
      card={(id) => { ctx.view.card(id); return ctx.store.card(id); }}
      label={(id) => { ctx.view.labels(); return ctx.store.label(id); }}
      href={(card) => itemHash(ctx.slug(), ctx.kind, card.number)}
      open={(card) => props.open(card.number)}
      groupOf={(id) => { ctx.view.card(id); return ctx.store.card(id)?.status_id; }}
      onOrder={props.onOrder}
      item={props.item}
      keyboard={props.keyboard}
      groupJump
      footer={(group) => {
        const column = () => { ctx.view.column(group.id); return group.id; };
        const filterMore = () => ctx.filterHasMore?.(group.id);
        const filtered = () => filterMore() !== undefined;
        const paging = () => filterMore() ?? ctx.store.hasMore(column());
        const loading = () => filtered() ? ctx.filterLoading?.(group.id) : ctx.store.isLoading(column());
        const failed = () => filtered() ? ctx.filterGroupError?.(group.id) !== undefined : ctx.store.pageError(column());
        const stale = () => !filtered() && ctx.store.isStale(column());
        const [reloading, setReloading] = createSignal(false);
        const refreshing = () => !filtered() && reloading();
        createEffect(() => {
          if (!filtered() && !stale() && paging() && !loading() && !failed() && ctx.store.failures(group.id) > 0) {
            void ctx.controller.loadMore(group.id);
          }
        });
        const retry = (): void => {
          if (filtered()) { ctx.loadMoreFiltered?.(group.id, failed()); return; }
          if (!stale()) { void ctx.controller.loadMore(group.id, failed()); return; }
          setReloading(true);
          void ctx.controller.load().catch(() => ctx.notify("Could not refresh the board.")).finally(() => setReloading(false));
        };
        return (
          <Show when={stale() || paging()}>
            <Show when={!stale() || failed()} fallback={<span class="muted" role="status">Refreshing…</span>}>
              <Show when={failed() && !stale()}>
                <span class="column-error" role="alert">
                  Could not load more {ctx.kind === "project" ? "projects" : "tasks"}.
                </span>
              </Show>
              <Button size="sm" variant="ghost" class="list-more" busy={loading() || refreshing()} onClick={retry}>
                {refreshing() ? "Refreshing…" : loading() ? "Loading…" : failed() ? "Retry" : "Load more"}
              </Button>
            </Show>
          </Show>
        );
      }}
    />
  );
}
