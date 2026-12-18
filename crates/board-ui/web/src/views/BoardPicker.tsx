import { createResource, For, Show, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { allBoards } from "./allBoards";
import "../styles/picker.css";
import { allowsBoardSelfJoin } from "../features";
import { redactText } from "../safeLinks";
import type { InboxUi } from "./Inbox";
import type { WaitingUi } from "./Waiting";
import type { Identity } from "../session";
import { FindPr, hasPullRequests } from "./PullRequests";
import { Topbar } from "./Topbar";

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
      <Topbar
        client={props.client}
        identity={props.identity}
        title="Boards"
        actions={
          <Show when={hasPullRequests(props.client.manifest)}>
            <FindPr rpc={props.client.rpc} onUnauthorized={props.onUnauthorized} />
          </Show>
        }
        waiting={props.waiting}
        inbox={props.inbox}
      />
      <main class="picker">
        <Show when={!boards.error} fallback={<p class="notice error">Could not load boards.</p>}>
          <Show when={boards()} fallback={<p class="muted">Loading…</p>}>
            {(list) => (
              <Show
                when={list().length > 0}
                fallback={
                  <p class="muted">
                    <Show when={allowsBoardSelfJoin(props.client.manifest?.features)} fallback="You don’t have access to any boards. Ask a board administrator for access.">
                      No boards yet. Create one with <code>board board create &lt;slug&gt;</code>.
                    </Show>
                  </p>
                }
              >
                <ul class="picker-list">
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
