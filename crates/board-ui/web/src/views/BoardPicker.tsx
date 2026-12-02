import { createResource, For, Show, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import type { BoardSummary } from "../api/types";
import { redactText } from "../safeLinks";
import { InboxButton, type InboxUi } from "./Inbox";
import { WaitingEntry, type WaitingUi } from "./Waiting";
import type { Identity } from "../session";
import { FindPr, hasPullRequests } from "./PullRequests";
import { SignedIn } from "./SignedIn";
import { Brand } from "./Topbar";

const MAX_PAGES = 20;

/**
 * Every board `list_boards` returns (the boards the viewer can read), in its
 * order: the picker, the unified view and the item panel's dependency board
 * select.
 */
export async function allBoards(client: Pick<ApiClient, "rpc">): Promise<BoardSummary[]> {
  const boards: BoardSummary[] = [];
  let after: string | undefined;
  for (let page = 0; page < MAX_PAGES; page += 1) {
    const result = await client.rpc("list_boards", { limit: 500, after });
    boards.push(...result.items);
    if (!result.next) break;
    after = result.next;
  }
  return boards;
}

export function BoardPicker(props: { client: ApiClient; identity: Identity; inbox: InboxUi | null; waiting?: WaitingUi | null; onUnauthorized: () => void }): JSX.Element {
  const [boards] = createResource(async () => {
    try {
      return await allBoards(props.client);
    } catch (e) {
      if (isApiError(e) && e.code === "unauthorized") props.onUnauthorized();
      throw e;
    }
  });
  return (
    <div class="app">
      <header class="topbar">
        <Brand />
        <span class="crumb-sep" aria-hidden="true">
          /
        </span>
        <h1 class="board-name">Boards</h1>
        <span class="spacer" />
        <Show when={hasPullRequests(props.client.manifest)}>
          <FindPr rpc={props.client.rpc} onUnauthorized={props.onUnauthorized} />
        </Show>
        <WaitingEntry waiting={props.waiting} identity={props.identity} manifest={props.client.manifest} />
        <Show when={props.inbox}>{(inbox) => <InboxButton inbox={inbox()} />}</Show>
        <SignedIn agent={props.client.agent} identity={props.identity} />
      </header>
      <main class="picker">
        <Show when={!boards.error} fallback={<p class="notice error">Could not load boards.</p>}>
          <Show when={boards()} fallback={<p class="muted">Loading…</p>}>
            {(list) => (
              <Show
                when={list().length > 0}
                fallback={
                  <p class="muted">
                    No boards yet. Create one with <code>board board create &lt;slug&gt;</code>.
                  </p>
                }
              >
                <ul class="board-list">
                  <li>
                    <a class="board-item unified-item" href="#/unified" data-testid="unified-entry">
                      <span class="board-item-name">Unified</span>
                      <span class="board-item-desc">Every board's tasks in one view</span>
                    </a>
                  </li>
                  <For each={list()}>
                    {(b) => (
                      <li>
                        <a class="board-item" href={`#/b/${encodeURIComponent(b.slug)}`} data-slug={b.slug}>
                          <span class="board-item-name" title={redactText(b.name)}>
                            {redactText(b.name)}
                          </span>
                          <span class="board-item-slug" title={b.slug}>
                            {b.slug}
                          </span>
                          <Show when={b.description}>
                            <span class="board-item-desc">{redactText(b.description ?? "")}</span>
                          </Show>
                        </a>
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            )}
          </Show>
        </Show>
      </main>
    </div>
  );
}
