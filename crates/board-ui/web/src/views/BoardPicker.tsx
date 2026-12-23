import { createComputed, createMemo, createResource, createSignal, For, onCleanup, Show, type JSX, type Resource } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { reloadOnAccessEnd } from "../accessEnd";
import type { BoardSummary } from "../api/types";
import "../styles/picker.css";
import { allowsBoardSelfJoin } from "../features";
import { boardHash } from "../route";
import { redactText } from "../safeLinks";
import type { InboxUi } from "./Inbox";
import type { Identity } from "../session";
import { Topbar } from "./Topbar";

const MAX_PAGES = 20;

/**
 * Every board `list_boards` returns (the boards the viewer can read), in its
 * order: the picker, the unified view and the item panel's dependency board
 * select.
 */
export async function allBoards(client: Pick<ApiClient, "rpc">, signal?: AbortSignal, complete?: (boards: BoardSummary[]) => void | Promise<void>): Promise<BoardSummary[]> {
  const boards: BoardSummary[] = [];
  let after: string | undefined;
  for (let page = 0; page < MAX_PAGES; page += 1) {
    signal?.throwIfAborted();
    const result = await client.rpc("list_boards", { limit: 500, after }, signal);
    boards.push(...result.items);
    if (!result.next) {
      if (!signal?.aborted && complete) await complete(boards);
      break;
    }
    after = result.next;
  }
  return boards;
}

/** A board can move between pages while the viewer still has access. */
export async function boardAccessEnded(client: ApiClient, previous: Iterable<string>, ids: Set<string>, signal?: AbortSignal): Promise<boolean> {
  for (const board of previous) {
    if (signal?.aborted) return false;
    if (ids.has(board)) continue;
    try {
      await client.rpc("get_board", { board }, signal);
    } catch (error) {
      if (!signal?.aborted && isApiError(error) && error.status === 404 && error.code === "not_found") {
        return true;
      }
    }
  }
  return false;
}

function inventory(client: ApiClient, inbox: InboxUi | null) {
  const [request, publish] = createSignal<Promise<BoardSummary[]>>();
  const [searchScope, setScope] = createSignal(1);
  const resetSearch = (): void => { setScope((scope) => scope + 1); };
  const hosted = !allowsBoardSelfJoin(client.manifest?.features);
  const previous = new Set<string>();
  let active: AbortController | undefined;
  let readers = 0;
  const scan = async (): Promise<BoardSummary[]> => {
    while (readers) {
      const controller = new AbortController();
      active = controller;
      try {
        const list = await allBoards(client, controller.signal, hosted ? async (boards) => {
          const ids = new Set(boards.map((board) => board.id));
          for (const id of ids) previous.add(id);
          if (await boardAccessEnded(client, previous, ids, controller.signal) && !controller.signal.aborted) reloadOnAccessEnd(client.rpc);
        } : undefined);
        if (!controller.signal.aborted) return list;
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
    resetSearch();
    refresh();
  };
  const hostedInbox = hosted ? inbox : null;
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
      inventories.delete(client);
    });
  };
  return { request, refresh, subscribe, searchScope, resetSearch, ensure: () => { if (!active) refresh(); } };
}

const inventories = new WeakMap<ApiClient, ReturnType<typeof inventory>>();

export function boardResource(props: { client: ApiClient; inbox: InboxUi | null; onUnauthorized: () => void }, enabled = () => true) {
  const client = props.client;
  const shared = inventories.get(client) ?? inventory(client, props.inbox);
  inventories.set(client, shared);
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
  return { boards, searchScope: shared.searchScope, resetSearch: shared.resetSearch, reload: () => { if (enabled()) shared.refresh(); } };
}

export function boardRows(boards: Resource<BoardSummary[]>) {
  const list = () => boards.error ? undefined : boards();
  const byId = createMemo(() => new Map(list()?.map((board) => [board.id, board])));
  const ids = createMemo(() => [...byId().keys()]);
  return { list, byId, ids };
}

export function BoardPicker(props: { client: ApiClient; identity: Identity; inbox: InboxUi | null; onUnauthorized: () => void }): JSX.Element {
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
                    <span class="board-item-name">Unified</span>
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
                          <span class="board-item-name" title={name()}>{name()}</span>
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
