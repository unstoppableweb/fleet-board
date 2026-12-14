import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show, type JSX } from "solid-js";
import type { Status } from "../api/types";
import { Card } from "./Card";
import { redactText } from "../safeLinks";
import { StatusGlyph } from "../ui/StatusGlyph";
import { HEX, OVERSCAN, PREFETCH, ROW, type BoardCtx } from "./context";

/** A windowed column: only the visible rows plus overscan are in the DOM. */
export function Column(props: { status: Status; ctx: BoardCtx }): JSX.Element {
  const { ctx } = props;
  const id = (): string => props.status.id;
  let scroll: HTMLDivElement | undefined;
  const [top, setTop] = createSignal(0);
  const [height, setHeight] = createSignal(800);

  // The shown ids. With a filter or the activity sort on, a card's own change
  // (a label added or removed, its owner active again) can change whether it
  // matches or where it sorts, so each loaded card is tracked.
  const ids = createMemo((): readonly string[] => {
    ctx.view.column(id());
    if (!ctx.filtering() && !ctx.sortedByActivity()) return ctx.store.columnIds(id());
    for (const card of ctx.store.columnIds(id())) ctx.view.card(card);
    return ctx.ids(id());
    // The store splices its id arrays in place: every notice is a change.
  }, undefined, { equals: false });
  const length = (): number => ids().length;
  const noun = (): string => (ctx.kind === "project" ? "projects" : "tasks");
  const total = (): number => {
    ctx.view.column(id());
    return ctx.store.total(id());
  };
  const more = (): boolean => {
    ctx.view.column(id());
    return ctx.store.hasMore(id());
  };
  const failed = (): boolean => {
    ctx.view.column(id());
    return ctx.store.pageError(id());
  };
  const stale = (): boolean => {
    ctx.view.column(id());
    return ctx.store.isStale(id());
  };
  const range = createMemo(() => {
    const n = length();
    const start = Math.max(0, Math.floor(top() / ROW) - OVERSCAN);
    const end = Math.min(n, Math.ceil((top() + height()) / ROW) + OVERSCAN);
    return { start, end: Math.max(start, end) };
  });
  // A dragged card stays rendered (and focused) even when the column scrolls
  // it out of the window, so a keyboard drag can always be dropped or cancelled.
  const pinned = createMemo(() => {
    const task = ctx.dragging();
    if (task === null) return -1;
    const index = ids().indexOf(task);
    const { start, end } = range();
    return index >= 0 && (index < start || index >= end) ? index : -1;
  });
  const visible = createMemo(() => {
    const { start, end } = range();
    const shown = ids();
    const slice = shown.slice(start, end);
    const extra = pinned();
    const pinnedId = extra >= 0 ? shown[extra] : undefined;
    return pinnedId === undefined ? slice : [...slice, pinnedId];
  });
  const rowOf = (i: number): number => {
    const { start, end } = range();
    return i >= end - start ? pinned() : start + i;
  };

  // The controller enforces backoff and the error state, so re-running this
  // on every column notice cannot turn a failing request into a loop.
  createEffect(() => {
    const { end } = range();
    ctx.view.column(id());
    if (more() && !ctx.store.isLoading(id()) && end + PREFETCH >= length()) {
      void ctx.controller.loadMore(id());
    }
  });

  onMount(() => {
    if (!scroll) return;
    const el = scroll;
    setHeight(el.clientHeight || 800);
    const observer = new ResizeObserver(() => setHeight(el.clientHeight));
    observer.observe(el);
    onCleanup(() => observer.disconnect());
  });

  const glyphColor = (): string | undefined => {
    const color = props.status.color;
    return color && HEX.test(color) ? color : undefined;
  };

  return (
    <section
      class="column"
      data-status={id()}
      data-status-name={redactText(props.status.name)}
      aria-label={redactText(`${props.status.name}, ${total()} ${noun()}`)}
    >
      <header class="column-head">
        <StatusGlyph category={props.status.role === "duplicate" ? "duplicate" : props.status.category} color={glyphColor()} />
        <h2 class="column-name" title={redactText(props.status.name)}>
          {redactText(props.status.name)}
        </h2>
        <Show when={stale()}>
          <span class="column-stale" title="The column's order changed; reloading it">
            Refreshing…
          </span>
        </Show>
        <span
          class="column-total"
          data-total={total()}
          data-shown={ctx.filtering() ? length() : undefined}
          title={ctx.filtering() ? `${length()} loaded ${noun()} match the filters, of ${total()}` : undefined}
        >
          {ctx.filtering() ? `${length()}/${total()}` : total()}
        </span>
        {/* No "+" on the Duplicate column: nothing is created as a duplicate. */}
        <Show when={props.status.role !== "duplicate"}>
          <button
            type="button"
            class="column-new"
            data-testid="column-new"
            aria-label={redactText(`New ${ctx.kind === "project" ? "project" : "task"} in ${props.status.name}`)}
            title={redactText(`New ${ctx.kind === "project" ? "project" : "task"} in ${props.status.name}`)}
            onClick={() => ctx.create(props.status.id)}
          >
            +
          </button>
        </Show>
      </header>
      <div
        class="column-scroll"
        classList={{ stale: stale() }}
        data-scroll
        data-stale={stale() ? "true" : "false"}
        ref={scroll} onScroll={(e) => setTop(e.currentTarget.scrollTop)}>
        <div class="column-space" data-space style={{ height: `${(length() + (more() ? 1 : 0)) * ROW}px` }}>
          <For each={visible()}>{(task, i) => <Card id={task} top={rowOf(i()) * ROW} ctx={ctx} />}</For>
          <Show when={more()}>
            <div class="column-more" style={{ transform: `translateY(${length() * ROW}px)` }}>
              <Show when={failed()} fallback="Loading…">
                <span class="column-error" role="alert" data-testid="page-error">
                  Could not load more {noun()}.{" "}
                  <button type="button" class="retry" onClick={() => void ctx.controller.loadMore(id(), true)}>
                    Retry
                  </button>
                </span>
              </Show>
            </div>
          </Show>
          <Show when={length() === 0 && !more() && !(ctx.filtering() && ctx.allEmpty?.())}>
            <div class="column-empty">{ctx.filtering() ? "No matches" : `No ${noun()}`}</div>
          </Show>
        </div>
      </div>
    </section>
  );
}
