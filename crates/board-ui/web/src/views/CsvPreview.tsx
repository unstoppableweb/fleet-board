import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import { SearchField } from "../ui/SearchField";
import { OVERSCAN } from "./context";
import { hiddenCsv, parseCsv } from "./csv";
import { redactShown } from "./previewCut";
import type { PreviewTab } from "./previewTabs";
import "../styles/csv-preview.css";

interface CsvProps {
  text: string;
  masked: boolean;
  dismiss: () => void;
  tab: PreviewTab;
  panel: HTMLElement;
}

export default function CsvPreview(props: CsvProps): JSX.Element {
  const parsed = createMemo(() => {
    try {
      const result = props.masked ? hiddenCsv : parseCsv(props.text);
      return "error" in result ? { error: result.error } : { table: result };
    } catch {
      return { error: "Could not check the CSV. Showing source." };
    }
  });
  const [source, setSource] = props.tab.mode;
  const raw = () => <pre class="preview-text" data-testid="preview-text">{props.text}</pre>;
  if (props.panel.querySelector('[data-testid="lazy-retry"]:focus')) props.panel.focus({ preventScroll: true });
  onMount(() => props.panel.scrollTo(props.tab.left, props.tab.top));
  return (
    <Show when={parsed().table} fallback={<>
      <Button size="sm" disabled ref={button => createEffect(() => { button.title = parsed().error ?? ""; })}>Table</Button>
      <p class="preview-cut" role="status">{parsed().error}</p>{raw()}
    </>}>
      {result => {
        const rows = () => result().rows;
        const columns = () => rows()[0]!.length;
        const first = () => result().header ? 1 : 0;
        const [query, setQuery] = createSignal("");
        const [index, setIndex] = createSignal(0, { equals: false });
        const needle = createMemo(() => new RegExp(`(${query().replace(/[.*+?^${}()|[\]\\]/g, "\\$&")})`, "iu"));
        const matches = createMemo(() => {
          const found: number[] = [];
          if (query().length < 2) return found;
          const pattern = needle();
          rows().forEach((row, line) => row.forEach((field, column) => {
            if (pattern.test(field)) found.push(line * row.length + column);
          }));
          return found;
        });
        const current = () => matches()[index()];
        const content = (field: string, cell: number) => {
          if (cell !== current()) return field;
          const maxMarks = 100;
          const parts = field.split(needle(), 2 * maxMarks + 2);
          return parts.length > 2 * maxMarks + 1 ? field : parts.map((part, index) => index % 2 ? <mark>{part}</mark> : part);
        };
        const excerpt = () => {
          const cell = current();
          if (cell === undefined) return;
          const field = rows()[Math.floor(cell / columns())]![cell % columns()]!;
          const start = field.search(needle());
          const end = start + query().length + 12;
          return redactShown((start > 12 ? "…" : "") + field.slice(Math.max(0, start - 12), end) + (end < field.length ? "…" : ""), true);
        };
        const step = (by: number) => {
          const count = matches().length;
          if (count) setIndex((index() + by + count) % count);
        };
        let input!: HTMLInputElement;
        let tools!: HTMLDivElement;
        const panel = props.panel;
        const keys = (event: KeyboardEvent) => {
          if (source() || event.isComposing || event.defaultPrevented) return;
          if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "f" && !event.altKey && !event.shiftKey) {
            input.focus({ preventScroll: true });
            input.select();
          } else if (event.key === "Escape" && query()) {
            input.focus({ preventScroll: true });
            setQuery("");
          } else if (event.target === input && event.key === "Escape" && !event.repeat) props.dismiss();
          else if (event.target === input && event.key === "Enter") step(event.shiftKey ? -1 : 1);
          else return;
          event.preventDefault();
          event.stopPropagation();
        };
        panel.addEventListener("keydown", keys);
        onCleanup(() => panel.removeEventListener("keydown", keys));

        function Table(): JSX.Element {
          let table!: HTMLTableElement;
          const pane = panel.parentElement!;
          const [height, setHeight] = createSignal(28);
          const [toolbar, setToolbar] = createSignal(0);
          const [viewport, setViewport] = createSignal(0);
          const [paneHeight, setPaneHeight] = createSignal(0);
          const [width, setWidth] = createSignal(0);
          const [top, setTop] = createSignal(0);
          const start = () => Math.min(rows().length, Math.max(first(), Math.floor(top() / height()) - OVERSCAN));
          const end = () => Math.min(rows().length, Math.ceil((top() + viewport()) / height()) + OVERSCAN);
          const scroll = () => setTop(panel.scrollTop);
          onMount(() => {
            const measure = () => {
              const size = table.querySelector("tr[aria-rowindex]")?.getBoundingClientRect().height;
              if (size) setHeight(size);
              tools.style.maxHeight = `${Math.max(0, panel.clientHeight - (first() + 1) * Math.ceil(height()) - 2)}px`;
              setToolbar(tools.offsetHeight);
              setViewport(panel.clientHeight);
              setPaneHeight(pane.clientHeight);
              setWidth(panel.clientWidth);
            };
            measure();
            const observer = new ResizeObserver(measure);
            observer.observe(panel);
            observer.observe(pane);
            observer.observe(tools);
            observer.observe(table);
            panel.addEventListener("scroll", scroll);
            panel.scrollTo(props.tab.left, props.tab.top);
            scroll();
            onCleanup(() => {
              observer.disconnect();
              tools.style.maxHeight = "";
              panel.removeEventListener("scroll", scroll);
            });
          });
          createEffect(() => {
            const cell = current();
            if (cell === undefined) return;
            const line = Math.floor(cell / columns());
            const columnWidth = table.offsetWidth / columns();
            panel.scrollTo((cell % columns() + 0.5) * columnWidth - width() / 2,
              line * height() - (viewport() - toolbar() - (1 - first()) * height()) / 2);
            const bottom = panel.getBoundingClientRect().top + toolbar() + (line + 1) * height() - panel.scrollTop;
            pane.scrollTop = Math.ceil(pane.scrollTop + bottom - pane.getBoundingClientRect().top - paneHeight());
            scroll();
          });
          const spacer = (count: number) => (
            <tr aria-hidden="true" style={{ "--csv-space": `${count * height()}px` }}><td colspan={columns()} /></tr>
          );
          return (
            <table ref={table} class="csv-table" aria-rowcount={rows().length}
              style={{ "--csv-columns": String(columns()), "--csv-tools": `${toolbar()}px` }}>
              <Show when={result().header}>
                <thead><tr aria-rowindex={1}>
                  <For each={rows()[0]}>{(field, column) => <th scope="col" classList={{ found: current() === column() }}>{content(field, column())}</th>}</For>
                </tr></thead>
              </Show>
              <tbody>
                {spacer(start() - first())}
                <For each={rows().slice(start(), end())}>{(row, offset) => {
                  const line = () => start() + offset();
                  return (
                    <tr aria-rowindex={line() + 1}>
                      <For each={row}>{(field, column) => <td classList={{ found: current() === line() * columns() + column() }}>{content(field, line() * columns() + column())}</td>}</For>
                    </tr>
                  );
                }}</For>
                {spacer(rows().length - end())}
              </tbody>
            </table>
          );
        }

        const toggle = (rawMode: boolean) => (
          <span class="csv-mode">
            <Button size="sm" variant="ghost"
              ref={button => createEffect(() => button.setAttribute("aria-pressed", String(source() === rawMode)))}
              onClick={() => { setQuery(""); setSource(rawMode); }}>
              {rawMode ? "Source" : "Table"}
            </Button>
          </span>
        );
        return (
          <>
            <div ref={tools} class="csv-tools" role="group" aria-label="CSV preview">
              {toggle(false)}{toggle(true)}
              <Show when={!source()}>
                <SearchField label="Find in CSV" placeholder="Find in CSV" ref={element => { input = element; }}
                  value={query()} onInput={value => { setIndex(0); setQuery(value); }} />
                <Show when={query().length >= 2}>
                  <div class="csv-steps">
                    <span role="status">{matches().length ? `${index() + 1} of ${matches().length} ${matches().length === 1 ? "cell" : "cells"}` : "No matches"}</span>
                    <Button size="sm" disabled={!matches().length} onClick={() => step(-1)}>Previous</Button>
                    <Button size="sm" disabled={!matches().length} onClick={() => step(1)}>Next</Button>
                  </div>
                  <Show when={excerpt()}>{text => <span class="csv-match">{text()}</span>}</Show>
                </Show>
              </Show>
            </div>
            <Show when={!source()} fallback={raw()}><Table /></Show>
          </>
        );
      }}
    </Show>
  );
}
