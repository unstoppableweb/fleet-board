import { createEffect, createMemo, createSignal, For, on, onCleanup, Show, type JSX } from "solid-js";
import type { ApiClient } from "../api/client";
import { allowsBoardSelfJoin } from "../features";
import { boardHash, settingsHash, type BoardRoute } from "../route";
import { redactText } from "../safeLinks";
import { readPreference, writePreference } from "../settings";
import { Button } from "../ui/Button";
import { EntityIcon } from "../ui/EntityIcon";
import { ChevronDownIcon, navIcon, svg } from "../ui/icons";
import { boardResource, boardRows } from "./BoardPicker";
import { Divider } from "./Divider";
import type { InboxUi } from "./Inbox";
import { SECTIONS } from "./Navigation";
import "../styles/left-nav.css";

// Keep these drawings in the board tree's lazy chunk.
const TasksIcon = (): JSX.Element => navIcon("M2 5l1.5 1.5 2.5-3M8 5h6M2 11l1.5 1.5 2.5-3M8 11h6");
const ProjectsIcon = (): JSX.Element => navIcon("m8 1.75 6 3.5v5.5l-6 3.5-6-3.5v-5.5Zm-6 3.5 6 3.5 6-3.5M8 8.75v5.5");
const GearIcon = (): JSX.Element => svg(<g fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"><circle cx="8" cy="8" r="2.2" /><circle cx="8" cy="8" r="4.6" /><path d="M8 1.5v1.8m0 9.4v1.8M1.5 8h1.8m9.4 0h1.8M3.4 3.4l1.3 1.3m6.6 6.6l1.3 1.3m0-9.2l-1.3 1.3m-6.6 6.6l-1.3 1.3" /></g>);

const destinations = ["task", "project", "settings"] as const;

export default function LeftNav(props: {
  client: ApiClient;
  inbox: InboxUi | null;
  view: string | null;
  route: { board?: { id?: string }; settings: string | null; item: number | null; unifiedItem: { slug: string } | null };
  pageOpen?: boolean;
  wide: boolean;
  visible: boolean;
  connection?: string;
  setSearchScope(scope: number): void;
  onUnauthorized: () => void;
}): JSX.Element {
  const saved = readPreference(SECTIONS);
  const [open, setOpen] = createSignal(saved.boardsOpen !== false);
  const [expanded, setExpanded] = createSignal<Set<string> | undefined>(Array.isArray(saved.expandedIds)
    ? new Set(saved.expandedIds.slice(0, 10000).filter((id): id is string => typeof id === "string")) : undefined);
  const route = createMemo((): BoardRoute | null => {
    const key = props.view;
    if (props.pageOpen && props.route.unifiedItem) {
      return { kind: key === "favorites/projects" ? "project" : "task", slug: props.route.unifiedItem.slug };
    }
    if (!key) return null;
    const space = key.indexOf(" ");
    if (space < 0) return null;
    return { kind: key.slice(0, space) === "project" ? "project" : "task", slug: key.slice(space + 1) };
  });
  const client = props.client;
  const hosted = !allowsBoardSelfJoin(client.manifest?.features);
  const destination = createMemo((previous: string | null | undefined) => {
    if (props.pageOpen && previous !== undefined) return previous;
    const board = route();
    return board ? boardHash(board.slug, "task") : props.view;
  });
  const enabled = createMemo(() => hosted || open());
  const { boards, reload: read, searchScope, resetSearch } = boardResource(props, enabled);
  createEffect(() => props.setSearchScope(searchScope()));
  const { list, byId, ids } = boardRows(boards);
  const current = createMemo(() => props.route.board?.id ?? list()?.find((board) => board.id === route()?.slug || board.slug === route()?.slug)?.id);
  const active = (id: string) => expanded()?.has(id) ?? current() === id;
  createEffect(on(current, (id, previous) => {
    if (previous && id && props.route.item && !expanded()) setExpanded(new Set([previous, id]));
  }));
  createEffect(on(() => props.pageOpen && current(), (id) => {
    if (!props.pageOpen) return;
    setOpen(true);
    if (id && !expanded()?.has(id)) setExpanded(new Set(expanded()).add(id));
  }));
  let refresh: ReturnType<typeof setTimeout>;
  const reload = (): void => {
    clearTimeout(refresh);
    read();
  };
  client.onBoardsChanged = (event) => {
    const kind = event?.kind;
    if (kind && kind !== "board_updated" && kind !== "board_deleted" && !kind.startsWith("member_")) return;
    if (!event || kind === "board_deleted" || (hosted && kind === "member_left" &&
      (event.data as { agent?: { id?: string } } | null)?.agent?.id === client.agent?.id)) {
      resetSearch();
    }
    clearTimeout(refresh);
    refresh = setTimeout(reload, 100);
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
  createEffect(on(destination, (next, previous) => {
    if (previous !== undefined && next && next !== "unified" && (hosted || (route() && !current()))) reload();
  }));
  const store = (): void => {
    const selected = expanded();
    writePreference(SECTIONS, { boardsOpen: open(), expandedIds: selected && (list() ? ids().filter(active) : [...selected]) });
  };
  if (hosted) createEffect(on(ids, (next, previous) => {
    if (previous?.some((id) => !byId().has(id))) resetSearch();
    const selected = expanded();
    if (list() && selected && [...selected].some((id) => !byId().has(id))) {
      setExpanded(new Set(next.filter(active)));
      store();
    }
  }));
  const toggle = (id: string): void => {
    const next = new Set(ids().filter(active));
    if (next.has(id)) next.delete(id);
    else next.add(id);
    setExpanded(next);
    store();
  };
  const kind = () => props.route.settings !== null ? "settings" : route()?.kind;
  return (
    <>
      <h2 class="nav-heading">
        <button type="button" class="nav-row" aria-controls="nav-boards" aria-expanded={open()} data-current={!open() && route() ? "" : undefined}
          onClick={() => { setOpen(!open()); store(); }}>Boards <ChevronDownIcon /></button>
      </h2>
      <div id="nav-boards" hidden={!open()}>
        <Show when={!boards.error} fallback={<p>Could not load boards. <Button variant="link" onClick={reload}>Retry</Button></p>}>
          <Show when={list()} fallback={<p class="muted">Loading boards…</p>}>
            <ul>
              <For each={ids()} fallback={<li class="muted">{allowsBoardSelfJoin(client.manifest?.features) ? "No boards yet." : "No readable boards."} <a href="#/">Board list</a></li>}>
                {(id) => {
                  const board = () => byId().get(id);
                  const slug = () => board()?.slug ?? "";
                  const name = () => redactText(board()?.name || slug());
                  const label = () => redactText(`${name()} (${slug()})`);
                  return (
                    <li>
                      <button type="button" class="nav-row" aria-expanded={active(id)} aria-controls={`nav-${id}`}
                        data-current={current() === id && (props.pageOpen || !active(id)) ? "" : undefined} aria-label={label()}
                        data-testid="nav-board" data-slug={slug()} onClick={() => toggle(id)}>
                        <Show when={open() && props.visible}>
                          <EntityIcon icon={board()?.icon} color={board()?.color} size={16} fallback={id} />
                        </Show>
                        <span title={label()}>{name()}</span><ChevronDownIcon />
                      </button>
                      <ul id={`nav-${id}`} aria-label={label()} hidden={!active(id)}>
                        <For each={active(id) ? destinations : []}>{(target) => (
                          <li><a class="nav-row" data-nav-board={id} href={target === "settings" ? settingsHash(slug()) : boardHash(slug(), target)}
                            data-testid={target === "settings" && current() === id ? "board-settings-open" : undefined}
                            aria-current={id === current() && kind() === target ? "page" : undefined}>
                            {target === "task" ? <><TasksIcon />Tasks</> : target === "project" ? <><ProjectsIcon />Projects</> : <><GearIcon />Settings</>}
                          </a></li>
                        )}</For>
                      </ul>
                    </li>
                  );
                }}
              </For>
            </ul>
          </Show>
        </Show>
      </div>
      <Show when={props.wide}><Divider controls="left-nav" rail /></Show>
    </>
  );
}
