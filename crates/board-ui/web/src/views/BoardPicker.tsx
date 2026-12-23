import { createComputed, createMemo, createResource, createSignal, For, onCleanup, Show, type JSX, type Resource } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import type { BoardSummary } from "../api/types";
import "../styles/picker.css";
import { allowsBoardSelfJoin } from "../features";
import { boardHash } from "../route";
import { onEnd } from "../store/access";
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
export async function allBoards(client: Pick<ApiClient, "rpc"> & Partial<Pick<ApiClient, "access">>, signal?: AbortSignal, complete?: () => void): Promise<BoardSummary[]> {
  // The pages are joined: a scan that an access end fell into is not returned, and starts again.
  for (;;) {
    const generation = client.access?.generation;
    const ended = (): boolean => client.access?.generation !== generation;
    const boards: BoardSummary[] = [];
    let after: string | undefined;
    let last = false;
    try {
      for (let page = 0; page < MAX_PAGES && !last; page += 1) {
        signal?.throwIfAborted();
        const result = await client.rpc("list_boards", { limit: 500, after }, signal);
        boards.push(...result.items);
        after = result.next;
        last = !after;
      }
    } catch (error) {
      if (!ended()) throw error;
    }
    if (ended()) continue;
    if (last) complete?.();
    return boards;
  }
}

/** The boards of each client's last complete scan. */
const listed = new WeakMap<ApiClient, Set<string>>();

/** Ends the access to each board that the last complete scan listed and this one does not. */
function noteInventory(client: ApiClient, boards: readonly BoardSummary[]): void {
  let known = listed.get(client);
  if (!known) {
    const ids = (known = new Set<string>());
    listed.set(client, ids);
    // A board whose end is known already is not ended again here.
    onEnd((board) => { if (board) ids.delete(board); });
  }
  const now = new Set(boards.map((board) => board.id));
  const gone = [...known].filter((id) => !now.has(id));
  known.clear();
  for (const id of now) known.add(id);
  for (const id of gone) client.access.end(id);
}

function inventory(client: ApiClient, inbox: InboxUi | null) {
  const [request, publish] = createSignal<Promise<BoardSummary[]>>();
  const [searchScope, setScope] = createSignal(1);
  const resetSearch = (): void => { setScope((scope) => scope + 1); };
  let active: AbortController | undefined;
  let readers = 0;
  const scan = async (): Promise<BoardSummary[]> => {
    while (readers) {
      const controller = new AbortController();
      active = controller;
      let complete = false;
      try {
        const list = await allBoards(client, controller.signal, () => { complete = true; });
        if (!controller.signal.aborted) {
          if (complete) noteInventory(client, list);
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
    onCleanup(props.inbox.onReset((board) => mutate((list) => board ? list?.filter((entry) => entry.id !== board) : undefined)));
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
