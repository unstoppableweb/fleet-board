import { createEffect, createMemo, createResource, createSignal, For, on, onCleanup, Show, useContext, type JSX } from "solid-js";
import { errorCode, errorReason, type ApiClient } from "../api/client";
import type { ResultOf } from "../api/types";
import { setClipboardData as setTransferText } from "../egress";
import { allowsBoardSelfJoin } from "../features";
import { boardHash, settingsHash, type BoardRoute } from "../route";
import { redactText } from "../safeLinks";
import { readPreference, writePreference } from "../settings";
import { Button, IconButton } from "../ui/Button";
import { EntityIcon } from "../ui/EntityIcon";
import { MoreIcon, navIcon, NavTriangle, svg } from "../ui/icons";
import { registerShortcut } from "../ui/shortcuts";
import { boardResource, boardRows } from "./BoardPicker";
import { Divider } from "./Divider";
import type { InboxUi } from "./Inbox";
import { lazyPanel } from "./lazy";
import { Navigation, SECTIONS } from "./Navigation";
import "../styles/left-nav.css";

// Keep these drawings in the board tree's lazy chunk.
const TasksIcon = (): JSX.Element => navIcon("M2 5l1.5 1.5 2.5-3M8 5h6M2 11l1.5 1.5 2.5-3M8 11h6");
const ProjectsIcon = (): JSX.Element => navIcon("m8 1.75 6 3.5v5.5l-6 3.5-6-3.5v-5.5Zm-6 3.5 6 3.5 6-3.5M8 8.75v5.5");
const GearIcon = (): JSX.Element => svg(<g fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"><circle cx="8" cy="8" r="2.2" /><circle cx="8" cy="8" r="4.6" /><path d="M8 1.5v1.8m0 9.4v1.8M1.5 8h1.8m9.4 0h1.8M3.4 3.4l1.3 1.3m6.6 6.6l1.3 1.3m0-9.2l-1.3 1.3m-6.6 6.6l-1.3 1.3" /></g>);

const destinations = ["task", "project", "settings"] as const;
const OrderMenu = lazyPanel(() => import("../ui/Menu").then((module) => module.Menu), "board order actions");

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
  const notify = useContext(Navigation)?.notify;
  const canOrder = client.agent && client.manifest?.features.includes("board.order.v1");
  const [order, { mutate, refetch }] = createResource<ResultOf<"get_board_order"> | undefined, boolean>(
    () => canOrder && props.visible && open(),
    (_, { value }) => client.rpc("get_board_order", {}).catch(() => value),
  );
  const ordered = createMemo(() => [...new Set([...(order()?.ids.filter((id) => byId().has(id)) ?? []), ...ids()])]);
  const [saving, setSaving] = createSignal(false);
  const [announcement, announce] = createSignal("");
  const [menu, setMenu] = createSignal<{ id: string; anchor: HTMLButtonElement }>();
  const [dragging, drag] = createSignal<string>();
  const [line, setLine] = createSignal<{ id: string; after: boolean }>();
  const editable = () => !!order() && !order.loading && !boards.loading && ids().length > 1 && ids().length < 10_000;
  const move = async (id: string, to: number): Promise<void> => {
    const previous = order();
    const next = ordered().slice();
    const from = next.indexOf(id);
    if (!previous || !editable() || saving() || from < 0 || from === to || to < 0 || to >= next.length) return;
    next.splice(from, 1);
    next.splice(to, 0, id);
    const focused = document.activeElement;
    setSaving(true);
    try {
      const saved = await client.rpc("set_board_order", { ids: next, if_revision: previous.revision });
      mutate({ ids: next, revision: saved.revision });
      announce(`Moved ${redactText(byId().get(id)?.name ?? "board")} to position ${to + 1} of ${next.length}.`);
    } catch (error) {
      const conflict = errorReason(error) === "board_order_changed";
      if (conflict || errorCode(error) === "not_found") {
        read();
        await refetch();
      }
      notify?.(conflict ? "Board order changed in another window." : "Could not save the board order.");
    } finally {
      setSaving(false);
      if (document.activeElement === focused || document.activeElement === document.body) {
        document.getElementById(`nav-row-${id}`)?.focus();
      }
    }
  };
  if (canOrder) for (const [step, way, arrow] of [[-1, "up", "Up"], [1, "down", "Down"]] as const) {
    onCleanup(registerShortcut({
      id: `nav.board.move.${way}`, key: `Alt+Arrow${arrow}`, scope: "board", label: `Move board ${way}`,
      when: () => editable() && !!document.activeElement?.matches("#nav-boards [data-board-id]"),
      run: () => {
        const id = (document.activeElement as HTMLElement).dataset.boardId!;
        void move(id, ordered().indexOf(id) + step);
      },
    }));
  }
  const stopDrag = (): void => { drag(undefined); setLine(undefined); };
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
          onClick={() => { setOpen(!open()); store(); }}>Boards<NavTriangle /></button>
      </h2>
      <div id="nav-boards" hidden={!open()}>
        <Show when={!boards.error} fallback={<p>Could not load boards. <Button variant="link" onClick={reload}>Retry</Button></p>}>
          <Show when={list()} fallback={<p class="muted">Loading boards…</p>}>
            <ul>
              <For each={ordered()} fallback={<li class="muted">{allowsBoardSelfJoin(client.manifest?.features) ? "No boards yet." : "No readable boards."} <a href="#/">Board list</a></li>}>
                {(id) => {
                  const board = () => byId().get(id);
                  const slug = () => board()?.slug ?? "";
                  const name = () => redactText(board()?.name || slug());
                  const label = () => redactText(`${name()} (${slug()})`);
                  return (
                    <li data-dragging={dragging() === id ? "" : undefined}
                      data-drop={line()?.id === id ? (line()?.after ? "after" : "before") : undefined}
                      onDragOver={(e) => {
                        if (!dragging() || dragging() === id) return setLine(undefined);
                        e.preventDefault();
                        const bounds = e.currentTarget.getBoundingClientRect();
                        setLine({ id, after: e.clientY > bounds.top + bounds.height / 2 });
                      }}
                      onDragLeave={(e) => { if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setLine(undefined); }}
                      onDrop={(e) => {
                        const from = dragging(), target = line();
                        if (!from || target?.id !== id) return;
                        e.preventDefault();
                        const at = ordered().indexOf(id);
                        void move(from, at + Number(target.after) - Number(ordered().indexOf(from) < at));
                        stopDrag();
                      }}>
                      <div class="nav-board-row">
                      <button type="button" class="nav-row" aria-expanded={active(id)} aria-controls={`nav-${id}`}
                        id={`nav-row-${id}`} data-board-id={id} draggable={props.wide && editable() && !saving()}
                        aria-keyshortcuts={editable() ? "Alt+ArrowUp Alt+ArrowDown" : undefined}
                        onDragStart={(e) => {
                          if (e.dataTransfer) setTransferText(e.dataTransfer, name());
                          drag(id);
                        }} onDragEnd={stopDrag}
                        data-current={current() === id && (props.pageOpen || !active(id)) ? "" : undefined} aria-label={label()}
                        data-testid="nav-board" data-slug={slug()} onClick={() => toggle(id)}>
                        {open() && props.visible && (
                          <EntityIcon icon={board()?.icon} color={board()?.color} size={16} fallback={id} />
                        )}
                        <span title={label()}>{name()}</span><NavTriangle />
                      </button>
                      <Show when={editable()}>
                        <IconButton label={`Move ${name()}`} icon={MoreIcon} class="nav-board-menu" size="sm"
                          aria-haspopup="menu" aria-expanded={menu()?.id === id}
                          onClick={({ currentTarget }) => {
                            if (currentTarget instanceof HTMLButtonElement) {
                              setMenu(menu()?.id === id ? undefined : { id, anchor: currentTarget });
                            }
                          }} />
                      </Show>
                      </div>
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
      <Show when={menu()} keyed>{({ id, anchor }) => (
        <OrderMenu open label="Board order" anchor={() => anchor} returnFocus={() => anchor} autoFocus="list"
          onOpenChange={() => setMenu(undefined)}
          items={[
            { id: "up", label: "Move up", shortcut: "nav.board.move.up", disabled: saving() || ordered()[0] === id },
            { id: "down", label: "Move down", shortcut: "nav.board.move.down", disabled: saving() || ordered().at(-1) === id },
          ]}
          onSelect={(item) => { void move(id, ordered().indexOf(id) + (item.id === "up" ? -1 : 1)); }} />
      )}</Show>
      <span class="sr-only" role="status">{announcement()}</span>
      <Show when={props.wide}><Divider controls="left-nav" rail /></Show>
    </>
  );
}
