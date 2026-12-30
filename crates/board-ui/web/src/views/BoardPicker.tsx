import { createComputed, createMemo, createResource, createSignal, For, onCleanup, Show, useContext, type JSX, type Resource } from "solid-js";
import { reloadOnAccessEnd } from "../accessEnd";
import { errorCode, isApiError, type ApiClient } from "../api/client";
import type { BoardId, BoardSummary, Rpc } from "../api/types";
import "../styles/picker.css";
import { allowsBoardSelfJoin } from "../features";
import { boardHash } from "../route";
import { redactText } from "../safeLinks";
import type { InboxUi } from "./Inbox";
import type { Identity } from "../session";
import { EntityIcon } from "../ui/EntityIcon";
import { AllTasksIcon } from "../ui/icons";
import { Topbar } from "./Topbar";
import { Navigation } from "./Navigation";

const MAX_PAGES = 20;

/**
 * Every board `list_boards` returns (the boards the viewer can read), in its
 * order: the picker, the unified view and the item panel's dependency board
 * select.
 */
export const allBoards = (client: Pick<ApiClient, "rpc">, signal?: AbortSignal, maxPages = MAX_PAGES): Promise<BoardSummary[]> =>
  boardPages((after) => client.rpc("list_boards", { limit: 500, after }, signal), signal, maxPages);
async function boardPages<T>(read: (after?: string) => Promise<{ items: T[]; next?: string }>, signal: AbortSignal | undefined, maxPages: number): Promise<T[]> {
  const boards: T[] = [];
  let after: string | undefined;
  for (let page = 0; page < maxPages; page += 1) {
    signal?.throwIfAborted();
    const result = await read(after);
    boards.push(...result.items);
    if (!result.next) break;
    after = result.next;
  }
  return boards;
}

export async function compareBoardAccess(client: ApiClient, shown: ReadonlySet<BoardId>, signal: AbortSignal): Promise<void> {
  const readable = new Set(await boardPages((after) => client.compareBoardsPage(after, signal), signal, Infinity));
  // A rename can move a board across the page boundary. Check omitted IDs directly.
  for (const id of shown) {
    if (signal.aborted) return;
    if (readable.has(id)) continue;
    try {
      await client.rpc("get_board", { board: id }, signal);
    } catch (error) {
      if (errorCode(error) !== "not_found") throw error;
      if (!signal.aborted) reloadOnAccessEnd(client.rpc);
      return;
    }
  }
}

function inventory(client: ApiClient, inbox: InboxUi | null) {
  const [request, publish] = createSignal<Promise<BoardSummary[]>>();
  const [known, setKnown] = createSignal<BoardSummary[]>();
  const [searchScope, setScope] = createSignal(1);
  const resetSearch = (): void => { setScope((scope) => scope + 1); };
  let active: AbortController | undefined;
  let readers = 0;
  const scan = async (): Promise<BoardSummary[]> => {
    while (readers) {
      const controller = new AbortController();
      active = controller;
      try {
        const list = await allBoards(client, controller.signal);
        if (!controller.signal.aborted) {
          setKnown(list);
          return list;
        }
      } catch (error) {
        if (!controller.signal.aborted) throw error;
      } finally {
        active = undefined;
      }
    }
    return [];
  };
  const refresh = (): void => {
    if (active) active.abort();
    else publish(scan());
  };
  const invalidate = (): void => {
    setKnown(undefined);
    resetSearch();
    refresh();
  };
  const hostedInbox = allowsBoardSelfJoin(client.manifest?.features) ? null : inbox;
  const offReset = hostedInbox?.onReset(invalidate);
  let hasCursor = !!hostedInbox?.controller.store.cursor;
  let interrupted = false;
  const offReload = hostedInbox?.controller.onReloaded(() => {
    if (hasCursor || request()) invalidate();
    else resetSearch();
    hasCursor = true;
    interrupted = false;
  });
  const subscribe = (): void => {
    readers++;
    if (hostedInbox) createComputed(() => {
      const state = hostedInbox.stream();
      if (state === "offline" || state === "reconnecting") interrupted = true;
      if (state === "live" && interrupted) {
        interrupted = false;
        invalidate();
      }
    });
    onCleanup(() => {
      if (--readers) return;
      offReset?.();
      offReload?.();
      active?.abort();
      inventories.delete(client.rpc);
    });
  };
  return { request, known, refresh, subscribe, searchScope, resetSearch, ensure: () => { if (!active) refresh(); } };
}

const inventories = new WeakMap<Rpc, ReturnType<typeof inventory>>();

export function knownBoard(rpc: Rpc, id: string): BoardSummary | undefined {
  return inventories.get(rpc)?.known()?.find((board) => board.id === id);
}

export function boardResource(props: { client: ApiClient; inbox: InboxUi | null; onUnauthorized: () => void }, enabled = () => true) {
  const client = props.client;
  const shared = inventories.get(client.rpc) ?? inventory(client, props.inbox);
  inventories.set(client.rpc, shared);
  shared.subscribe();
  createComputed(() => { if (enabled()) shared.ensure(); });
  const [boards, { mutate }] = createResource<BoardSummary[], Promise<BoardSummary[]>>(shared.request, async (request) => {
    try {
      return await request;
    } catch (error) {
      if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
      throw error;
    }
  });
  if (props.inbox && !allowsBoardSelfJoin(client.manifest?.features)) {
    onCleanup(props.inbox.onReset(() => mutate(undefined)));
  }
  const read = () => {
    if (boards.error) shared.ensure();
    return (boards.state === "ready" ? boards() : undefined) ?? shared.request();
  };
  return { boards, read, searchScope: shared.searchScope, resetSearch: shared.resetSearch, reload: () => { if (enabled()) shared.refresh(); } };
}
export const useBoardInventory = (nav = useContext(Navigation)!) => {
  const { boards, read } = boardResource({ client: nav.client, inbox: nav.favoritesInbox, onUnauthorized: () => undefined });
  return { byId: boardRows(boards).byId, read };
};

export function boardRows(boards: Resource<BoardSummary[]>) {
  const list = () => boards.error ? undefined : boards();
  const byId = createMemo(() => new Map(list()?.map((board) => [board.id, board])));
  const ids = createMemo(() => [...byId().keys()]);
  return { list, byId, ids };
}

export function BoardPicker(props: { client: ApiClient; identity: Identity; inbox: InboxUi | null; onUnauthorized: () => void } | { retry: () => void }): JSX.Element {
  if ("retry" in props) return <><p class="muted" role="status">Too many inbox updates. The board check is paused.</p><button type="button" class="tool" onClick={props.retry}>Try again</button></>;
  const { boards } = boardResource(props);
  const { list, byId, ids } = boardRows(boards);
  return (
    <div class="app">
      <Topbar
        client={props.client}
        identity={props.identity}
        title="Boards"
        inbox={props.inbox}
      />
      <main class="picker">
        <Show when={!boards.error} fallback={<p class="notice error">Could not load boards.</p>}>
          <Show when={list()} fallback={<p class="muted">Loading…</p>}>
            <Show when={ids().length} fallback={
              <p class="muted">
                <Show when={allowsBoardSelfJoin(props.client.manifest?.features)} fallback="You don’t have access to any boards. Ask a board administrator for access.">
                  No boards yet. Create one with <code>board board create &lt;slug&gt;</code>.
                </Show>
              </p>
            }>
              <ul class="picker-list">
                <li>
                  <a class="board-item" href="#/unified" data-testid="unified-entry">
                    <span class="entity-label">
                      <AllTasksIcon />
                      <span class="board-item-name">Unified</span>
                    </span>
                    <span class="board-item-desc">Every board's tasks in one view</span>
                  </a>
                </li>
                <For each={ids()}>
                  {(id) => {
                    const board = () => byId().get(id);
                    const slug = () => board()?.slug ?? "";
                    const name = () => redactText(board()?.name ?? "");
                    return (
                      <li>
                        <a class="board-item" href={boardHash(slug(), "task")} data-slug={slug()}>
                          <span class="entity-label">
                            <EntityIcon icon={board()?.icon} color={board()?.color} fallback={id} />
                            <span class="board-item-name" title={name()}>{name()}</span>
                          </span>
                          <span class="board-item-slug" title={slug()}>{slug()}</span>
                          <Show when={board()?.description}>
                            {(description) => <span class="board-item-desc">{redactText(description())}</span>}
                          </Show>
                        </a>
                      </li>
                    );
                  }}
                </For>
              </ul>
            </Show>
          </Show>
        </Show>
      </main>
    </div>
  );
}
