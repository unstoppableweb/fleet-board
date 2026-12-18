import { createEffect, createMemo, createResource, createSignal, For, on, onCleanup, Show, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { allowsBoardSelfJoin } from "../features";
import { boardHash, parseRouteKey, settingsHash } from "../route";
import { redactText } from "../safeLinks";
import { readPreference, writePreference } from "../settings";
import { Button } from "../ui/Button";
import { ChevronDownIcon } from "../ui/icons";
import { allBoards } from "./allBoards";
import { FindPr } from "./FindPr";
import { SettingsMenu } from "./NavAccount";
import { navWidth, WIDTH_KEY } from "./navWidth";
import { hasPullRequests } from "./PullRequests";
import "../styles/left-nav.css";

const SECTIONS = "board.nav.sections.v1";

type ResizeProps = { width: number; resize: (width: number) => void };

function ResizeHandle(props: ResizeProps): JSX.Element {
  let handle!: HTMLDivElement;
  let drag: { id: number; start: number; offset: number } | undefined;
  let frame = 0;
  const [viewport, setViewport] = createSignal(window.innerWidth);
  const clamp = (value: number) => navWidth(value, viewport());
  const size = () => clamp(props.width);
  const release = (): void => {
    cancelAnimationFrame(frame);
    if (!drag) return;
    const { id, start } = drag;
    drag = undefined;
    props.resize(start);
    if (handle.hasPointerCapture(id)) handle.releasePointerCapture(id);
  };
  const measure = (): void => {
    release();
    setViewport(window.innerWidth);
  };
  window.addEventListener("resize", measure);
  onCleanup(() => {
    release();
    window.removeEventListener("resize", measure);
  });
  const save = (next: number): void => {
    release();
    const widthPx = clamp(next);
    props.resize(widthPx);
    writePreference(WIDTH_KEY, { widthPx });
  };
  return (
    <div ref={handle} class="nav-resize" tabIndex={0} role="separator" aria-label="Navigation width"
      aria-description="Drag or use arrow keys. Home and End set the limits. Enter or double-click resets."
      aria-controls="left-nav" aria-orientation="vertical" aria-valuenow={size()}
      aria-valuemin={200} aria-valuemax={clamp(360)} aria-valuetext={`${size()} pixels`}
      onDblClick={() => save(240)}
      onKeyDown={(event) => {
        if (event.altKey || event.metaKey || event.ctrlKey || event.isComposing) return;
        const step = event.shiftKey ? 32 : 8;
        if (event.key === "Escape" && drag) release();
        else if (drag) return;
        else if (event.key === "ArrowLeft") save(size() - step);
        else if (event.key === "ArrowRight") save(size() + step);
        else if (event.key === "Home") save(200);
        else if (event.key === "End") save(360);
        else if (event.key === "Enter") save(240);
        else return;
        event.preventDefault();
        event.stopPropagation();
      }}
      onPointerDown={(event) => {
        if (!event.isPrimary || event.button !== 0 || drag) return;
        handle.focus();
        handle.setPointerCapture(event.pointerId);
        drag = { id: event.pointerId, start: props.width, offset: size() - event.clientX };
      }}
      onPointerMove={(event) => {
        if (drag?.id !== event.pointerId) return;
        const next = clamp(event.clientX + drag.offset);
        cancelAnimationFrame(frame);
        frame = requestAnimationFrame(() => props.resize(next));
      }}
      onPointerUp={(event) => {
        if (drag?.id === event.pointerId) save(event.clientX + drag.offset);
      }}
      onPointerCancel={(event) => { if (drag?.id === event.pointerId) release(); }}
      onLostPointerCapture={(event) => { if (drag?.id === event.pointerId) release(); }}
    />
  );
}

export default function LeftNav(props: ResizeProps & {
  client: ApiClient;
  view: string | null;
  settings: boolean;
  wide: boolean;
  connection?: string;
  onUnauthorized: () => void;
}): JSX.Element {
  const saved = readPreference(SECTIONS);
  const [open, setOpen] = createSignal(saved.boardsOpen !== false);
  const [expanded, setExpanded] = createSignal<Set<string> | undefined>(Array.isArray(saved.expandedIds)
    ? new Set(saved.expandedIds.slice(0, 10000).filter((id): id is string => typeof id === "string")) : undefined);
  const route = createMemo(() => props.view?.includes(" ") ? parseRouteKey(props.view) : null);
  const client = props.client;
  const [boards, { refetch }] = createResource(open, async () => {
    try {
      const list = await allBoards(client);
      return new Map(list.map((board) => [board.id, board]));
    } catch (error) {
      if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
      throw error;
    }
  });
  const list = () => boards.error ? undefined : boards();
  const ids = createMemo(() => Array.from(list()?.keys() ?? []));
  const current = createMemo(() => ids().find((id) => id === route()?.slug || list()?.get(id)?.slug === route()?.slug));
  const active = (id: string) => expanded()?.has(id) ?? current() === id;
  const reload = (): void => { if (open() && !boards.loading) void refetch(); };
  let refresh: ReturnType<typeof setTimeout>;
  client.onBoardsChanged = (kind) => {
    if (kind && kind !== "board_updated" && kind !== "board_deleted" && !kind.startsWith("member_")) return;
    clearTimeout(refresh);
    const retry = (): void => {
      if (boards.loading) refresh = setTimeout(retry, 250);
      else reload();
    };
    refresh = setTimeout(retry, 100);
  };
  onCleanup(() => {
    clearTimeout(refresh);
    client.onBoardsChanged = undefined;
  });
  createEffect(on(() => props.connection, (state, previous) => {
    if (state === "live" && (previous === "offline" || previous === "reconnecting")) reload();
  }));
  window.addEventListener("focus", reload);
  onCleanup(() => window.removeEventListener("focus", reload));
  createEffect(on(() => route()?.slug, (slug) => {
    if (slug && !current()) reload();
  }, { defer: true }));
  const store = (): void => {
    const selected = expanded();
    writePreference(SECTIONS, { boardsOpen: open(), expandedIds: selected && (list() ? ids().filter(active) : [...selected]) });
  };
  const toggle = (id: string): void => {
    const next = new Set(ids().filter(active));
    if (next.has(id)) next.delete(id);
    else next.add(id);
    setExpanded(next);
    store();
  };
  const kind = () => props.settings ? "settings" : route()?.kind;
  return (
    <>
      <Show when={hasPullRequests(props.client.manifest)}>
        <FindPr rpc={props.client.rpc} onUnauthorized={props.onUnauthorized} />
      </Show>
      <h2 class="nav-heading">
        <button type="button" class="nav-row" aria-controls="nav-boards" aria-expanded={open()} data-current={!open() && route() ? "" : undefined}
          onClick={() => { setOpen(!open()); store(); }}>Boards <ChevronDownIcon /></button>
      </h2>
      <div id="nav-boards" hidden={!open()}>
        <Show when={!boards.error} fallback={<p>Could not load boards. <Button variant="link" onClick={reload}>Retry</Button></p>}>
          <Show when={list()} fallback={<p class="muted">Loading boards…</p>}>
            <ul>
              <For each={ids()} fallback={<li class="muted">{allowsBoardSelfJoin(props.client.manifest?.features) ? "No boards yet." : "No readable boards."} <a href="#/">Board list</a></li>}>
                {(id) => {
                  const board = () => list()?.get(id);
                  const slug = () => board()?.slug ?? "";
                  const name = () => redactText(board()?.name || slug());
                  const label = () => redactText(`${name()} (${slug()})`);
                  return (
                    <li>
                      <button type="button" class="nav-row" aria-expanded={active(id)} aria-controls={`nav-${id}`}
                        data-current={current() === id && !active(id) ? "" : undefined} aria-label={label()}
                        data-testid="nav-board" data-slug={slug()} onClick={() => toggle(id)}>
                        <ChevronDownIcon /><span title={label()}>{name()}</span>
                      </button>
                      <ul id={`nav-${id}`} aria-label={label()} hidden={!active(id)}>
                        <Show when={active(id)}>
                          <For each={["task", "project", "settings"] as const}>{(target) => (
                            <li><a class="nav-row" href={target === "settings" ? settingsHash(slug()) : boardHash(slug(), target)}
                              data-testid={target === "settings" && current() === id ? "board-settings-open" : undefined}
                              aria-current={id === current() && kind() === target ? "page" : undefined}>
                              {target === "task" ? "Tasks" : target === "project" ? "Projects" : "Settings"}
                            </a></li>
                          )}</For>
                        </Show>
                      </ul>
                    </li>
                  );
                }}
              </For>
            </ul>
          </Show>
        </Show>
      </div>
      <div class="nav-footer"><SettingsMenu /></div>
      <Show when={props.wide}><ResizeHandle width={props.width} resize={props.resize} /></Show>
    </>
  );
}
