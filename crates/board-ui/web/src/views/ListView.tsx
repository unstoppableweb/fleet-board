import { createEffect, createMemo, createSignal, For, mapArray, onCleanup, onMount, Show, type JSX } from "solid-js";
import type { Status } from "../api/types";
import { itemHash } from "../route";
import { redactText } from "../safeLinks";
import { readPreference, writePreference } from "../settings";
import { registerShortcut } from "../ui/shortcuts";
import { minuteNow } from "./clock";
import { HEX, OVERSCAN, type BoardCtx } from "./context";
import { GroupedRows, type RowGroup } from "./GroupedRows";
import "../styles/list-view.css";

const ROW_HEIGHT = 44;

export default function ListView(props: {
  ctx: BoardCtx;
  viewKey: string;
  statuses: () => readonly Status[];
  onOrder: (order: (() => Iterable<string>) | undefined) => void;
  open: (number: number) => void;
  keyboard: () => boolean;
}): JSX.Element {
  const { ctx, viewKey } = props;
  const saved = readPreference(viewKey).closed;
  const [closed, setClosed] = createSignal<ReadonlySet<string>>(new Set(Array.isArray(saved) ? saved.filter((id) => typeof id === "string") : []));
  const [selected, setSelected] = createSignal<string>();
  const [viewport, setViewport] = createSignal({ top: 0, height: 0 });
  let scroll!: HTMLDivElement;
  const refresh = (): void => { setViewport({ top: scroll.scrollTop, height: scroll.clientHeight }); };
  onMount(() => {
    const observer = new ResizeObserver(refresh);
    observer.observe(scroll);
    if (scroll.firstElementChild) observer.observe(scroll.firstElementChild);
    onCleanup(() => observer.disconnect());
  });

  const groups = mapArray(props.statuses, (status): RowGroup<string> => {
    const rows = createMemo(() => {
      ctx.view.column(status.id);
      if (ctx.filtering() || ctx.sortedByActivity()) {
        for (const id of ctx.store.columnIds(status.id)) ctx.view.card(id);
      }
      return ctx.ids(status.id);
    }, undefined, { equals: false });
    return {
      id: status.id,
      name: status.name,
      category: status.category,
      color: status.color && HEX.test(status.color) ? status.color : undefined,
      get rows() { return rows(); },
      get count() {
        ctx.view.column(status.id);
        const total = ctx.store.total(status.id);
        return ctx.filtering() ? `${rows().length}/${total}` : total;
      },
    };
  });
  const expanded = createMemo(() => groups().filter((group) => !closed().has(group.id)));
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
  const focusRow = (id: string): void => {
    setSelected(id);
    queueMicrotask(() => scroll.querySelector<HTMLElement>(`[data-task="${CSS.escape(id)}"]`)?.focus());
  };
  ctx.keepRowFocus = (id) => {
    const at = Array.from(order()).indexOf(id);
    return () => {
      if (!scroll.isConnected) return;
      const ids = Array.from(order());
      const target = ids.includes(id) ? id : ids[Math.max(0, Math.min(at, ids.length - 1))];
      if (target !== undefined) return focusRow(target);
      const status = ctx.store.card(id)?.status_id;
      if (status !== undefined) scroll.querySelector<HTMLElement>(`[data-status="${CSS.escape(status)}"] .grouped-toggle`)?.focus();
    };
  };
  onCleanup(() => { delete ctx.keepRowFocus; });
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

  return (
    <div class="board-list" ref={scroll} onScroll={refresh} style={{ "--list-row-height": `${ROW_HEIGHT}px` }}>
      <GroupedRows
        testid="list-view"
        groups={groups()}
        card={(id) => { ctx.view.card(id); return ctx.store.card(id); }}
        label={(id) => { ctx.view.labels(); return ctx.store.label(id); }}
        now={minuteNow}
        href={(card) => itemHash(ctx.slug(), ctx.kind, card.number)}
        open={(card) => props.open(card.number)}
        closed={closed()}
        onToggle={(next) => { setClosed(next); writePreference(viewKey, { ...readPreference(viewKey), closed: [...next] }); }}
        onSelect={(card) => setSelected(card.id)}
        window={(group, render) => {
          const [list, setList] = createSignal<HTMLUListElement>();
          const pinned = createMemo(() => {
            const rows = group.rows;
            const id = selected();
            return id !== undefined && ctx.store.card(id)?.status_id === group.id ? rows.indexOf(id) : -1;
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
        footer={(group) => {
          const paging = () => { ctx.view.column(group.id); return ctx.store.hasMore(group.id); };
          const loading = () => { ctx.view.column(group.id); return ctx.store.isLoading(group.id); };
          const failed = () => { ctx.view.column(group.id); return ctx.store.pageError(group.id); };
          return (
            <Show when={paging()}>
              <button type="button" class="tool list-more" disabled={loading()} onClick={() => void ctx.controller.loadMore(group.id, true)}>
                {loading() ? "Loading…" : failed() ? "Retry" : "Load more"}
              </button>
            </Show>
          );
        }}
      />
    </div>
  );
}
